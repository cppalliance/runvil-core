//! The chain record, the arena that holds it, the section walk rules, and
//! the chain lifecycle (chain start, finish, and subtree abort).

use std::fmt;
use std::num::{NonZeroU32, NonZeroUsize};
use std::ops::{Index, IndexMut};
use std::sync::{Arc, LazyLock, Mutex};

use mlua::Thread;
use runvil_context::{InferenceRequest, InferenceResponse, Projection, UsageAnchor};
use runvil_engine_types::ids::{AbandonReason, ChainId, TaskId};
use runvil_lua::{Answer, Blocked, LibraryKey, Request};
use runvil_prompt::{Block, BodyText, Section};
use runvil_types::{ErrorCode, ModelBinding, ModelId, place};
use runvil_vfs::Access;

use super::admission::SpawnRecord;
use super::{GENERIC_COMPLETION, Scheduler, prompt_origin};
use crate::execute::context::{ChainState, empty_args};
use crate::execute::run::EffectId;
use crate::execute::section_context::{SectionContext, TaskSeed};
use crate::section_path::{JumpTarget, SectionIndex, SectionPos, resolve_jump_target};
use crate::{Result, error};

/// What kind of chain a record is: the main walk, a `call`
/// child, or a task's backing chain, each with the links only that kind
/// has.
#[derive(Debug)]
pub(in crate::execute::scheduler) enum ChainKind {
    /// The main walk.
    Root,
    /// A `call` child, whose parent is blocked on it. The chain an
    /// `execute` starts is one too: it differs from the chain of a `call`
    /// only in the state it starts from, another prompt on a store of its
    /// own, so what the scheduler says of a `call` child holds for it.
    Call {
        /// The call parent blocked on this chain.
        parent: ChainIndex,
    },
    /// A spawned task's backing chain, a fanout arm included.
    Task {
        /// The spawner chain that owns this task.
        owner: ChainIndex,
    },
}

impl ChainKind {
    /// The call parent blocked on the chain, when it is a `call` child.
    pub(in crate::execute::scheduler) fn parent(&self) -> Option<ChainIndex> {
        match self {
            ChainKind::Call { parent } => Some(*parent),
            ChainKind::Root | ChainKind::Task { .. } => None,
        }
    }

    /// The enclosing chain in the task tree (`None` at the root walk).
    pub(in crate::execute::scheduler) fn enclosing(&self) -> Option<ChainIndex> {
        match self {
            ChainKind::Root => None,
            ChainKind::Call { parent } => Some(*parent),
            ChainKind::Task { owner } => Some(*owner),
        }
    }
}

/// A block's position in the section a chain runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct StreamBlockPosition(usize);

impl StreamBlockPosition {
    /// The section's first block.
    pub(super) const FIRST: StreamBlockPosition = StreamBlockPosition(0);

    /// The block after this one.
    pub(super) fn next(self) -> StreamBlockPosition {
        StreamBlockPosition(self.0 + 1)
    }

    /// The line the last Lua block in `blocks` at or before this one
    /// starts on, which a failure of the whole block is placed on: the
    /// section's last Lua block once this index has moved past its end.
    /// `None` when no Lua block comes at or before it.
    pub(super) fn lua_line(self, blocks: &[Block]) -> Option<NonZeroU32> {
        let last = self.0.min(blocks.len().checked_sub(1)?);
        blocks[..=last].iter().rev().find_map(|block| match block {
            Block::Lua(program) => Some(program.source_line()),
            _ => None,
        })
    }
}

/// A Lua block that is running or suspended: its coroutine and the answer
/// delivered for it.
#[derive(Debug)]
pub(in crate::execute::scheduler) struct Running {
    /// The block's coroutine handle; a block that returns disposes of it.
    pub(in crate::execute::scheduler) coroutine: Thread,
    /// The answer delivered for the suspended coroutine, taken at resume.
    pub(in crate::execute::scheduler) answer: Option<Result<Answer>>,
}

/// The section a chain has entered: built at each section entry and taken
/// at the section's end, at chain end, and at an abort.
pub(in crate::execute::scheduler) struct Entered {
    /// The section's running or suspended Lua block, `None` between
    /// blocks. Declared first: a suspended coroutine drops before the
    /// frame it runs in.
    pub(in crate::execute::scheduler) running: Option<Running>,
    /// The per-section frame (VM, `sys`, conversation, counts).
    pub(in crate::execute::scheduler) frame: SectionContext,
    /// The section's in-flight or next Lua/prose block: the running
    /// block's index while `running` is `Some`, otherwise the next block
    /// to start.
    pub(in crate::execute::scheduler) block: StreamBlockPosition,
    /// The pending Markdown buffer: the prose block the next Lua fence
    /// consumes, beside the prompt line it starts on, installed as that
    /// block's lazy `prose` template when the coroutine starts.
    pub(in crate::execute::scheduler) pending_prose: Option<(BodyText, NonZeroU32)>,
}

impl Entered {
    /// A fresh entry into `frame`'s section: no block running, the first
    /// block next, and no pending prose.
    pub(in crate::execute::scheduler) fn new(frame: SectionContext) -> Entered {
        Entered {
            running: None,
            frame,
            block: StreamBlockPosition::FIRST,
            pending_prose: None,
        }
    }

    /// The block at the section's block position in `blocks`, or `None`
    /// once they are exhausted.
    pub(in crate::execute::scheduler) fn block_in<'p>(
        &self,
        blocks: &'p [Block],
    ) -> Option<&'p Block> {
        blocks.get(self.block.0)
    }
}

/// The deepest nesting a chain may run at, counting `call` children,
/// executed prompts, and spawned tasks, fanout arms included; the first
/// level counts.
const MAX_CALL_DEPTH: usize = 8;

/// A chain's call nesting depth.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CallDepth(usize);

impl CallDepth {
    /// The depth of the root walk.
    pub(super) const ROOT: CallDepth = CallDepth(0);

    /// The depth a chain started one level deeper runs at.
    ///
    /// # Errors
    /// Returns a `CallDepthExceeded` failure when that depth passes the cap.
    pub(super) fn deeper(self) -> Result<CallDepth> {
        let depth = self.0 + 1;
        if depth > MAX_CALL_DEPTH {
            return Err(error::make_call_depth_exceeded_error(MAX_CALL_DEPTH));
        }
        Ok(CallDepth(depth))
    }

    /// The depth as a count of nesting levels.
    pub(super) fn get(self) -> usize {
        self.0
    }
}

/// What a suspended chain is parked on, from its dispatch until its
/// answer resumes it.
#[derive(Debug)]
pub(super) enum Parked {
    /// A simple suspension whose status is directly `Blocked` (`Chat`,
    /// `ToolCall`, `Store`, `Call`, or `Queued`).
    Simple(Blocked),
    /// A freshly spawned task chain awaiting its first admission.
    Unstarted(SpawnRecord),
    /// Work yielded during timer recovery, awaiting admission before
    /// dispatch. The suspended coroutine still has to receive its answer.
    Deferred(Box<Request>),
    /// The answers of a `tool_calls` batch, in call order: `None` while a
    /// call is in flight, its text or failure once it lands.
    Batch {
        slots: Box<[Option<Result<runvil_types::ToolReply>>]>,
        /// Number of empty slots. Each call can land only once.
        pending: usize,
    },
    /// The tasks of a `join_any` wait.
    Tasks(Vec<TaskId>),
    /// The inbox of the chain's task, read by `tasks.receive()`, or by
    /// `tasks.reply` once it published its result.
    Inbox {
        /// Whether the chain waits for a message.
        waiting: bool,
    },
}

impl Parked {
    /// What `tasks.status` reports the chain blocked on.
    fn blocked(&self) -> Blocked {
        match self {
            Parked::Simple(blocked) => *blocked,
            Parked::Unstarted(_) | Parked::Deferred(_) => Blocked::Queued,
            Parked::Batch { .. } => Blocked::ToolCall,
            Parked::Tasks(_) => Blocked::Tasks,
            Parked::Inbox { .. } => Blocked::Inbox,
        }
    }
}

/// A chain's walk: a stack of positions that is never empty, with the
/// current position on top.
#[derive(Debug)]
pub(super) struct Walk {
    /// The section the chain is running, or the next entry candidate while
    /// the chain is between sections.
    top: SectionPos,
    /// The jumpers of the suspended parent walks, outermost first.
    below: Vec<SectionPos>,
}

impl Walk {
    /// A walk at `start`, with no suspended parent.
    pub(super) fn new(start: SectionPos) -> Walk {
        Walk {
            top: start,
            below: Vec::new(),
        }
    }

    /// The current position.
    pub(super) fn current(&self) -> &SectionPos {
        &self.top
    }

    /// Falls through to the next sibling.
    pub(super) fn advance(&mut self) {
        self.top.index = self.top.index.next();
    }

    /// Moves to `target`: a descent suspends the current position below the
    /// target, and a sibling jump replaces it.
    pub(super) fn jump(&mut self, target: JumpTarget) {
        let jumper = std::mem::replace(&mut self.top, target.pos);
        if target.descends {
            self.below.push(jumper);
        }
    }

    /// Drops an exhausted child level and moves its parent past the
    /// jumper. Returns `false` at the root level, leaving the position
    /// unchanged.
    pub(super) fn pop(&mut self) -> bool {
        let Some(mut jumper) = self.below.pop() else {
            return false;
        };
        jumper.index = jumper.index.next();
        self.top = jumper;
        true
    }

    /// Drops any suspended parent walk frames when a chain ends.
    pub(super) fn clear_below(&mut self) {
        self.below.clear();
        self.below.shrink_to_fit();
    }

    #[cfg(test)]
    pub(super) fn has_below_for_test(&self) -> bool {
        !self.below.is_empty()
    }
}

/// The chain's pending loop request and most recent measured usage.
#[derive(Debug, Default)]
pub(in crate::execute::scheduler) struct ChatAnchor {
    in_flight: Option<(ModelId, Projection)>,
    measured: Option<(ModelId, UsageAnchor)>,
}

impl ChatAnchor {
    /// The newest measurement, for the precheck of the next dispatch to
    /// `model`.
    pub(in crate::execute::scheduler) fn measured(&self, model: &ModelId) -> Option<&UsageAnchor> {
        self.measured
            .as_ref()
            .filter(|(measured_by, _)| measured_by == model)
            .map(|(_, anchor)| anchor)
    }

    /// Records the projected messages of a round about to be sent to
    /// `model`.
    pub(in crate::execute::scheduler) fn sending(
        &mut self,
        model: ModelId,
        messages: impl Into<Projection>,
    ) {
        self.in_flight = Some((model, messages.into()));
    }

    /// Only a fitting round reaches `sending`. Its settings stay fixed until
    /// a catalog install clears the pending request, even for the same ID.
    pub(super) fn already_admitted(&self, request: &InferenceRequest) -> bool {
        self.in_flight
            .as_ref()
            .is_some_and(|(model, sent)| model == request.model() && sent == request.projection())
    }

    /// A recorded answer can describe a different deployment from the
    /// issuance. Only the deployment that counted the tokens can reuse them.
    pub(super) fn settle(&mut self, dispatch: &ModelId, reply: &InferenceResponse) {
        if let Some((model, messages)) = self.in_flight.take()
            && &model == dispatch
            && let Some(measurement) = messages.anchor(dispatch, reply)
        {
            self.measured = Some((model, measurement));
        }
    }

    pub(super) fn discard(&mut self) {
        self.in_flight = None;
    }

    #[cfg(test)]
    pub(super) fn has_data_for_test(&self) -> bool {
        self.in_flight.is_some() || self.measured.is_some()
    }
}

/// The walk can advance before the next frame is built. Keep the last
/// successful entry's name through that gap, including a failed entry.
pub(super) enum ChainLabel {
    Initial,
    Entered(Arc<str>),
    Cleared,
}

impl ChainLabel {
    pub(super) fn get<'a>(&'a self, walk: &Walk, ctx: &'a ChainState) -> &'a str {
        match self {
            Self::Initial => walk.current().name(ctx.prompt()),
            Self::Entered(name) => name,
            Self::Cleared => "",
        }
    }
}

/// One chain: a contained line of section execution.
pub(super) struct Chain {
    /// The chain's hierarchical [`ChainId`].
    pub(super) lineage: ChainId,
    /// The next child index under the chain's lineage.
    pub(super) next_child: u32,
    /// The next index a section entry takes under the chain's lineage as
    /// its `sys.id`.
    pub(super) next_entry: u32,
    /// What kind of chain this is, with the links only that kind has.
    pub(super) kind: ChainKind,
    /// Task chain whose admission slots this chain runs under (`None` on the main walk).
    pub(super) slot_owner: Option<ChainIndex>,
    /// The nearest enclosing task.
    pub(super) task: TaskId,
    /// A spawned task chain's `item` and `sys.index` seeds, shared by every
    /// section entry of that chain; empty on every other chain, and cleared
    /// when the chain ends.
    pub(super) seed: TaskSeed,
    /// What the chain's suspended request is parked on.
    pub(super) parked: Option<Parked>,
    /// The chain's fork of the run state.
    pub(super) ctx: ChainState,
    /// The chain's current model, shared with each section VM it enters.
    pub(super) selection: Arc<Mutex<Option<ModelBinding>>>,
    /// The chain's VFS access capability.
    pub(super) access: Option<Arc<Access>>,
    /// The section the chain has entered.
    pub(super) entered: Option<Entered>,
    /// The chain's walk through the prompt tree the run shares.
    pub(super) walk: Walk,
    /// The last section name, released when the chain ends.
    pub(super) entered_name: ChainLabel,
    /// The walk's `var` table.
    pub(super) var: Arc<serde_json::Value>,
    /// The chain's call nesting depth, which the recursion cap checks.
    pub(super) call_depth: CallDepth,
    /// The chain's effective admission limit.
    pub(super) concurrency: NonZeroUsize,
    /// The provider's token counts for the chain's `chat` rounds.
    pub(super) anchor: ChatAnchor,
}

impl fmt::Debug for Chain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Chain")
            .field("lineage", &self.lineage)
            .field("kind", &self.kind)
            .field("task", &self.task)
            .field("walk", &self.walk)
            .field("entered_name", &self.section_name())
            .field("block", &self.entered.as_ref().map(|entered| entered.block))
            .field("parked", &self.parked)
            .field("call_depth", &self.call_depth)
            .field("concurrency", &self.concurrency)
            .finish_non_exhaustive()
    }
}

impl Chain {
    /// Returns the chain's current model: the binding `models.use` last
    /// stored, else the model the chain started on. `None` means the caller
    /// supplied no model.
    ///
    /// # Errors
    /// Returns an `Internal` failure when the selection's lock is poisoned.
    pub(super) fn current_model(&self) -> Result<Option<ModelBinding>> {
        self.selection
            .lock()
            .map(|selection| selection.clone())
            .map_err(|_| error::make_internal_error("model selection lock was poisoned"))
    }

    /// The chain's access capability.
    ///
    /// # Errors
    /// Returns an `Internal` failure when the chain's capability is gone.
    pub(super) fn access(&self) -> Result<&Arc<Access>> {
        self.access
            .as_ref()
            .ok_or_else(|| error::make_internal_error("a live chain holds its access capability"))
    }

    /// Hands out the chain's next child id.
    ///
    /// # Errors
    /// Returns an `Internal` failure when one chain has started `u32::MAX`
    /// children.
    pub(super) fn next_child_id(&mut self) -> Result<ChainId> {
        let index = self.next_child;
        self.next_child = index
            .checked_add(1)
            .ok_or_else(|| error::make_internal_error("a chain's child count cannot exceed u32"))?;
        Ok(self.lineage.child(index))
    }

    /// Hands out the chain's next section-entry id.
    ///
    /// # Errors
    /// Returns an `Internal` failure when one chain has entered `u32::MAX`
    /// sections.
    pub(super) fn next_entry_id(&mut self) -> Result<String> {
        let index = self.next_entry;
        self.next_entry = index
            .checked_add(1)
            .ok_or_else(|| error::make_internal_error("a chain's entry count cannot exceed u32"))?;
        Ok(self.lineage.entry(index))
    }

    /// Whether the chain is a freshly spawned task awaiting its first admission.
    pub(super) fn is_unstarted(&self) -> bool {
        matches!(self.parked, Some(Parked::Unstarted(_)))
    }

    /// What `tasks.status` reports the chain blocked on, or `None` while
    /// it runs or between blocks.
    pub(super) fn blocked(&self) -> Option<Blocked> {
        let parked = self.parked.as_ref()?;
        let answered = self
            .entered
            .as_ref()
            .and_then(|entered| entered.running.as_ref())
            .is_some_and(|running| running.answer.is_some());
        if answered && !matches!(parked, Parked::Simple(Blocked::Queued)) {
            return None;
        }
        Some(parked.blocked())
    }

    /// Ends the chain's `join_any` wait when its set holds `task`, and
    /// reports whether it did.
    pub(super) fn end_wait_for(&mut self, task: &TaskId) -> bool {
        match &mut self.parked {
            Some(Parked::Tasks(set)) if set.contains(task) => {
                set.clear();
                true
            }
            _ => false,
        }
    }

    /// Whether the chain waits in `tasks.receive()` or `tasks.reply` for a
    /// message that has not arrived.
    pub(super) fn waits_on_inbox(&self) -> bool {
        matches!(self.parked, Some(Parked::Inbox { waiting: true }))
    }

    /// Ends the chain's inbox wait when no message has answered it yet,
    /// and reports whether it did.
    pub(super) fn end_inbox_wait(&mut self) -> bool {
        match &mut self.parked {
            Some(Parked::Inbox { waiting }) if *waiting => {
                *waiting = false;
                true
            }
            _ => false,
        }
    }

    /// Takes back the messages an inbox answer holds for the chain's
    /// suspended block, which has not resumed with it.
    pub(super) fn take_unread_messages(&mut self) -> Vec<String> {
        let Some(Entered {
            running: Some(running),
            ..
        }) = &mut self.entered
        else {
            return Vec::new();
        };
        match running.answer.take() {
            Some(Ok(Answer::Receive(text) | Answer::Reply(text))) => vec![text],
            Some(Ok(Answer::Arrivals(texts))) => texts,
            other => {
                running.answer = other;
                Vec::new()
            }
        }
    }

    /// Hands `answer` to the chain's suspended block, to be taken when
    /// the block resumes.
    ///
    /// # Errors
    /// Returns an `Internal` failure when the chain has no suspended block, or
    /// when its block already holds an answer.
    #[track_caller]
    pub(super) fn deliver(&mut self, answer: Result<Answer>) -> Result<()> {
        let Some(Entered {
            running: Some(running),
            ..
        }) = &mut self.entered
        else {
            return Err(error::make_internal_error(
                "a delivered answer implies a suspended block",
            ));
        };
        if running.answer.is_some() {
            return Err(error::make_internal_error(
                "a suspended block holds at most one delivered answer",
            ));
        }
        running.answer = Some(answer);
        Ok(())
    }

    /// The frame of the section the chain is running.
    ///
    /// # Errors
    /// Returns an `Internal` failure when the chain is between sections.
    #[track_caller]
    pub(super) fn frame(&self) -> Result<&SectionContext> {
        self.entered
            .as_ref()
            .map(|entered| &entered.frame)
            .ok_or_else(|| error::make_internal_error("a live chain holds its frame"))
    }

    /// The frame of the section the chain is running, mutably.
    ///
    /// # Errors
    /// As [`frame`](Self::frame).
    #[track_caller]
    pub(super) fn frame_mut(&mut self) -> Result<&mut SectionContext> {
        self.entered
            .as_mut()
            .map(|entered| &mut entered.frame)
            .ok_or_else(|| error::make_internal_error("a live chain holds its frame"))
    }

    /// The chain's current section name for observations and errors.
    pub(super) fn section_name(&self) -> &str {
        self.entered_name.get(&self.walk, &self.ctx)
    }

    /// Releases per-chain payloads that nothing reads after the chain ends.
    pub(super) fn clear_ended(&mut self) {
        self.entered_name = ChainLabel::Cleared;
        self.var = null_var();
        self.anchor = ChatAnchor::default();
        self.seed = TaskSeed::default();
        match self.selection.lock() {
            Ok(mut selection) => *selection = None,
            Err(poisoned) => *poisoned.into_inner() = None,
        }
        self.walk.clear_below();
        self.parked = None;
        self.ctx.release_ended();
    }

    /// Enters the chain's next section and reports whether one was entered.
    ///
    /// # Errors
    /// Returns the failure of frame construction.
    pub(super) fn enter_section(&mut self) -> Result<bool> {
        if self.walk.current().section(self.ctx.prompt()).is_none() {
            return Ok(false);
        }
        let section_id = self.next_entry_id()?;
        let Self {
            ctx,
            walk,
            seed,
            selection,
            task,
            var,
            entered,
            entered_name,
            ..
        } = self;
        let frame =
            SectionContext::new(ctx, selection, walk.current(), section_id, task, var, seed)?;
        *entered_name = ChainLabel::Entered(Arc::clone(frame.section_name()));
        *entered = Some(Entered::new(frame));
        Ok(true)
    }

    /// Reads the section's final `var` back, marks the frame completed, and
    /// tears the frame down.
    fn complete_section(&mut self, missing_msg: &'static str) -> Result<()> {
        let Self {
            ctx,
            walk,
            entered,
            var,
            ..
        } = self;
        let prompt = ctx.prompt().as_ref();
        let blocks = walk
            .current()
            .section(prompt)
            .map_or(&[][..], Section::blocks);
        let Some(Entered {
            mut frame, block, ..
        }) = entered.take()
        else {
            return Err(error::make_internal_error(missing_msg));
        };
        *var = Arc::new(
            frame
                .read_var()
                .map_err(|error| place(error, prompt.file(), block.lua_line(blocks)))?,
        );
        frame.mark_completed();
        Ok(())
    }

    /// Falls the chain through at its section's end.
    pub(super) fn end_section(&mut self) -> Result<()> {
        self.complete_section("a section end implies a live frame")?;
        self.walk.advance();
        Ok(())
    }

    /// Applies a jump's control transfer.
    pub(super) fn apply_jump(&mut self, path: &str, line: Option<NonZeroU32>) -> Result<()> {
        self.complete_section("a jump implies a live frame")?;
        let target = self
            .resolve_chain_target(path, None)
            .map_err(|error| place(error, self.ctx.prompt().file(), line))?;
        self.walk.jump(target);
        Ok(())
    }

    /// Resolves the relative `path` into the position the walk or a
    /// contained chain continues from.
    pub(super) fn resolve_chain_target(
        &self,
        path: &str,
        from: Option<&LibraryKey>,
    ) -> Result<JumpTarget> {
        resolve_jump_target(path, self.ctx.prompt(), self.walk.current(), from)
    }
}

/// One shared JSON null installed in place of an ended chain's `var` so
/// clearing an ended chain allocates nothing.
fn null_var() -> Arc<serde_json::Value> {
    static NULL: LazyLock<Arc<serde_json::Value>> =
        LazyLock::new(|| Arc::new(serde_json::Value::Null));
    Arc::clone(&NULL)
}

#[cfg(test)]
impl Chain {
    /// A chain of `kind` under `lineage` that admits at most `concurrency`
    /// tasks at once, holds no access, and has entered no section, for a
    /// test that fills an arena without a run.
    pub(in crate::execute::scheduler) fn for_test(
        lineage: ChainId,
        kind: ChainKind,
        concurrency: NonZeroUsize,
    ) -> Chain {
        use runvil_prompt::Prompt;

        use crate::execute::RunParams;
        use crate::test_support::scenario::{TEST_SEED, TEST_STARTED_AT};

        let source = "---\nname: t\ndescription: d\nrunvil: 0\n---\n\n## Only\n\ndone\n";
        let prompt = Prompt::parse(&|_: &str| Ok(source.to_owned()), "prompt")
            .expect("the test prompt parses");
        let ctx = ChainState::root(
            Arc::new(prompt),
            "{}",
            RunParams::new(TEST_SEED, TEST_STARTED_AT),
        );
        Chain {
            task: TaskId::from(lineage.clone()),
            lineage,
            next_child: 0,
            next_entry: 0,
            kind,
            slot_owner: None,
            seed: TaskSeed::default(),
            parked: None,
            ctx,
            selection: Arc::new(Mutex::new(None)),
            access: None,
            entered: None,
            walk: Walk::new(SectionPos::top(SectionIndex::FIRST)),
            entered_name: ChainLabel::Initial,
            var: empty_args(),
            call_depth: CallDepth::ROOT,
            concurrency,
            anchor: ChatAnchor::default(),
        }
    }
}

/// The most chains one run may start: the arena indexes chains by `u32`,
/// so the count is bounded by the index space.
const MAX_CHAINS: usize = u32::MAX as usize;

/// Arena index of a chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(in crate::execute::scheduler) struct ChainIndex(u32);

impl ChainIndex {
    /// The arena index as a `usize`.
    pub(in crate::execute::scheduler) fn index(self) -> usize {
        self.0 as usize
    }

    /// An index no arena handed out, for a test of a table that only
    /// compares indices.
    #[cfg(test)]
    pub(in crate::execute::scheduler) fn for_test(raw: u32) -> ChainIndex {
        ChainIndex(raw)
    }
}

/// The chain arena: every chain the run has started, indexed by
/// [`ChainIndex`].
pub(in crate::execute::scheduler) struct ChainArena {
    chains: Vec<Chain>,
    max_chains: usize,
}

impl ChainArena {
    /// An empty arena.
    pub(in crate::execute::scheduler) fn new() -> ChainArena {
        ChainArena {
            chains: Vec::new(),
            max_chains: MAX_CHAINS,
        }
    }

    /// Adds `chain` and returns the index that names it.
    pub(in crate::execute::scheduler) fn push(&mut self, mut chain: Chain) -> Result<ChainIndex> {
        if self.chains.len() >= self.max_chains {
            return Err(error::make_internal_error(
                "a run's chain count cannot exceed u32",
            ));
        }
        let id = ChainIndex(u32::try_from(self.chains.len()).map_err(|cause| {
            error::make_internal_error("a run's chain count cannot exceed u32").with_cause(&cause)
        })?);
        chain.slot_owner = match chain.kind {
            ChainKind::Root => None,
            ChainKind::Call { parent } => {
                self.chains.get(parent.index()).and_then(|p| p.slot_owner)
            }
            ChainKind::Task { .. } => Some(id),
        };
        self.chains.push(chain);
        Ok(id)
    }

    /// Every chain with its index, in the order the chains were pushed.
    pub(in crate::execute::scheduler) fn iter(&self) -> impl Iterator<Item = (ChainIndex, &Chain)> {
        (0..).map(ChainIndex).zip(&self.chains)
    }

    /// Every chain, mutably, in the order the chains were pushed.
    pub(in crate::execute::scheduler) fn iter_mut(&mut self) -> impl Iterator<Item = &mut Chain> {
        self.chains.iter_mut()
    }

    /// How many chains the run has started.
    #[cfg(test)]
    pub(in crate::execute::scheduler) fn len(&self) -> usize {
        self.chains.len()
    }

    /// The `call` children of `parent`, in the order they started.
    pub(in crate::execute::scheduler) fn call_children(
        &self,
        parent: ChainIndex,
    ) -> impl Iterator<Item = ChainIndex> {
        self.iter()
            .filter(move |(_, chain)| chain.kind.parent() == Some(parent))
            .map(|(child, _)| child)
    }

    /// The chain of `task` waiting in `tasks.receive()` or `tasks.reply`
    /// for a message that has not arrived, if one is.
    pub(in crate::execute::scheduler) fn inbox_reader(&self, task: &TaskId) -> Option<ChainIndex> {
        self.iter()
            .find_map(|(id, chain)| (&chain.task == task && chain.waits_on_inbox()).then_some(id))
    }

    /// Ends `owner`'s task wait if it contains `child`'s task, without
    /// cloning `child`'s [`TaskId`] when `owner` is not waiting on it.
    pub(in crate::execute::scheduler) fn end_wait_for_chain(
        &mut self,
        owner: ChainIndex,
        child: ChainIndex,
    ) -> bool {
        if owner == child {
            return false;
        }
        let Ok([owner_chain, child_chain]) =
            self.chains.get_disjoint_mut([owner.index(), child.index()])
        else {
            return false;
        };
        owner_chain.end_wait_for(&child_chain.task)
    }

    /// The tasks with a chain waiting in `tasks.receive()` or `tasks.reply`
    /// for a message that has not arrived, in id order.
    pub(in crate::execute::scheduler) fn inbox_waiters(&self) -> Vec<&TaskId> {
        let mut tasks: Vec<&TaskId> = self
            .iter()
            .filter(|(_, chain)| chain.waits_on_inbox())
            .map(|(_, chain)| &chain.task)
            .collect();
        tasks.sort_unstable();
        tasks.dedup();
        tasks
    }

    /// The chain that runs `task`'s work while the run waits between
    /// steps, when every live chain is parked.
    pub(in crate::execute::scheduler) fn leaf_of(&self, task: &TaskId) -> Option<ChainIndex> {
        self.chains
            .iter()
            .rposition(|chain| {
                &chain.task == task
                    && chain
                        .parked
                        .as_ref()
                        .is_some_and(|parked| !matches!(parked, Parked::Simple(Blocked::Call)))
            })
            .and_then(|index| u32::try_from(index).ok())
            .map(ChainIndex)
    }

    /// Shrinks the chain-count bound so a test can drive the overflow path.
    #[cfg(test)]
    pub(in crate::execute::scheduler) fn set_max_for_test(&mut self, limit: usize) {
        self.max_chains = limit;
    }
}

impl Index<ChainIndex> for ChainArena {
    type Output = Chain;

    fn index(&self, id: ChainIndex) -> &Chain {
        &self.chains[id.index()]
    }
}

impl IndexMut<ChainIndex> for ChainArena {
    fn index_mut(&mut self, id: ChainIndex) -> &mut Chain {
        &mut self.chains[id.index()]
    }
}

impl Scheduler {
    /// Creates one chain and returns its arena index.
    ///
    /// # Errors
    /// Returns an `Internal` failure when the run's chain count exceeds `u32`.
    pub(super) fn start_chain(
        &mut self,
        lineage: ChainId,
        ctx: ChainState,
        model: Option<ModelBinding>,
        access: Arc<Access>,
        start: SectionPos,
        kind: ChainKind,
        var: Arc<serde_json::Value>,
        call_depth: CallDepth,
        concurrency: NonZeroUsize,
    ) -> Result<ChainIndex> {
        let task = match &kind {
            ChainKind::Root => TaskId::from(ChainId::root()),
            ChainKind::Call { parent } => self.chains[*parent].task.clone(),
            ChainKind::Task { .. } => ctx.emitter().task().clone(),
        };
        self.chains.push(Chain {
            lineage,
            next_child: 0,
            next_entry: 0,
            kind,
            slot_owner: None,
            task,
            seed: TaskSeed::default(),
            parked: None,
            ctx,
            selection: Arc::new(Mutex::new(model)),
            access: Some(access),
            entered: None,
            walk: Walk::new(start),
            entered_name: ChainLabel::Initial,
            var,
            call_depth,
            concurrency,
            anchor: ChatAnchor::default(),
        })
    }

    /// Starts the root walk chain over the top-level sections, seeded with
    /// an empty `var`, on the `default` model, under the run's concurrency
    /// ceiling, and enqueues it.
    pub(super) fn start_root_walk(&mut self) -> Result<()> {
        let prompt = self.ctx.prompt();
        let blocks: &[Block] =
            runvil_prompt::detail::entry(prompt).map_or(&[], |section| section.blocks());
        let origin = prompt_origin(prompt, prompt.frontmatter().name(), blocks);
        let (access, scope) = runvil_vfs::detail::acquire_scope(self.ctx.vfs(), origin)
            .map_err(|cause| error::make_files_error(&cause))?;
        self.scope = Some(scope);
        let id = self.start_chain(
            ChainId::root(),
            self.ctx.clone(),
            self.models()?.assigned_default(),
            Arc::new(access),
            SectionPos::top(SectionIndex::FIRST),
            ChainKind::Root,
            empty_args(),
            CallDepth::ROOT,
            self.ctx.limits().max_concurrency,
        )?;
        self.ready.push_back(id);
        Ok(())
    }

    /// Enters the chain's next section and requeues it, or finishes the
    /// chain when its slice is exhausted. Returns `Some(result)` when the
    /// run ended.
    pub(super) fn advance_entry(&mut self, id: ChainIndex) -> Result<Option<Result<String>>> {
        if self.chains[id].enter_section()? || self.chains[id].walk.pop() {
            self.ready.push_back(id);
            return Ok(None);
        }
        Ok(self.finish(id, Ok(None)))
    }

    /// Finishes one chain. Returns `Some(result)` when the chain's end
    /// decided the run's result.
    pub(super) fn finish(
        &mut self,
        id: ChainIndex,
        outcome: Result<Option<String>>,
    ) -> Option<Result<String>> {
        let Chain {
            ctx,
            walk,
            kind,
            entered,
            access,
            ..
        } = &mut self.chains[id];
        let prompt = ctx.prompt().as_ref();
        let blocks = walk
            .current()
            .section(prompt)
            .map_or(&[][..], Section::blocks);
        let parent = kind.parent();
        let is_task = matches!(kind, ChainKind::Task { .. });
        let mut entered = entered.take();
        let access = access.take();
        let outcome = outcome.and_then(|returned| {
            if let Some(entered) = entered.as_mut() {
                let line = entered.block.lua_line(blocks);
                entered
                    .frame
                    .read_var()
                    .map_err(|error| place(error, prompt.file(), line))?;
                entered.frame.mark_completed();
            }
            Ok(returned)
        });
        drop(entered);
        let outcome = self.settle_owned_tasks(id, outcome);
        if let Some(access) = &access {
            self.join_owned_tasks(id, access);
        }
        drop(access);
        self.chains[id].clear_ended();
        self.admission.release(id);
        let outcome = match outcome {
            Err(error) if error.code == ErrorCode::Determinism => {
                return Some(Err(error));
            }
            outcome => outcome,
        };
        if is_task {
            return match self.complete_task(id, outcome.map(Option::unwrap_or_default)) {
                Ok(()) => None,
                Err(error) => Some(Err(error)),
            };
        }
        match parent {
            None => Some(outcome.map(|text| text.unwrap_or_else(|| GENERIC_COMPLETION.to_owned()))),
            Some(parent_id) => match self.answer_inline(parent_id, outcome.map(Answer::Call)) {
                Ok(()) => None,
                Err(error) => Some(Err(error)),
            },
        }
    }

    /// Aborts one chain and everything it transitively blocks on or owns.
    pub(super) fn abort_subtree(&mut self, id: ChainIndex) {
        let children: Vec<ChainIndex> = self.chains.call_children(id).collect();
        for child in children {
            self.abort_subtree(child);
        }
        self.abandon_owned_tasks(id, AbandonReason::OwnerAborted);
        self.ready.retain(|ready| *ready != id);
        for effect in self.effects.awaited_by(id) {
            self.abort_effect(effect);
        }
        let access = {
            let chain = &mut self.chains[id];
            chain.entered = None;
            chain.clear_ended();
            chain.access.take()
        };
        self.admission.drop_aborted(id);
        if let Some(access) = &access {
            self.join_owned_tasks(id, access);
        }
    }

    /// Withdraws one in-flight leaf effect whose chain stopped waiting on
    /// it.
    pub(super) fn abort_effect(&mut self, effect: EffectId) {
        if let Some((chain, exec)) = self.effects.orphan(effect) {
            self.end_tool_call(chain, exec);
        }
    }
}

#[cfg(test)]
mod tests {
    //! Tests for the chain's usage-anchor bookkeeping, walk stack, id
    //! counters, and the arena that holds the chains.

    use std::num::NonZeroUsize;
    use std::sync::Arc;

    use runvil_context::{InferenceRequest, InferenceResponse, SharedItem, UsageAnchor};
    use runvil_engine_types::ids::ChainId;
    use runvil_lua::Blocked;
    use runvil_types::{InferenceMetrics, ModelId, TokenUsage};

    use super::{Chain, ChainArena, ChainIndex, ChainKind, ChainLabel, ChatAnchor, Parked, Walk};
    use crate::section_path::{JumpTarget, SectionIndex, SectionPos};

    fn measured_reply(prompt: u32, completion: u32) -> InferenceResponse {
        let usage = TokenUsage::new(prompt, completion, prompt + completion);
        reply().with_metrics(InferenceMetrics::new().with_usage(Some(usage)))
    }

    fn request(text: &str) -> Vec<SharedItem> {
        vec![SharedItem::user(text)]
    }

    fn model(name: &str) -> ModelId {
        ModelId::new("test", name).expect("the test model name is valid")
    }

    #[test]
    fn a_chain_starts_with_no_measurement() {
        assert!(ChatAnchor::default().measured(&model("a")).is_none());
    }

    #[test]
    fn only_the_pending_deployment_and_projection_can_reuse_admission() {
        let mut anchor = ChatAnchor::default();
        let issued = InferenceRequest::prompt(model("a"), "first");
        anchor.sending(issued.model().clone(), issued.projection().clone());

        let other = ModelId::new("elsewhere", "a").unwrap();
        assert!(!anchor.already_admitted(&InferenceRequest::prompt(other, "first")));
        assert!(!anchor.already_admitted(&InferenceRequest::prompt(model("a"), "changed")));
        assert!(anchor.already_admitted(&issued));

        anchor.settle(issued.model(), &measured_reply(100, 20));
        assert!(!anchor.already_admitted(&issued));
    }

    fn reply() -> InferenceResponse {
        InferenceResponse::text("display label", "ok").unwrap()
    }

    #[test]
    fn a_round_that_reported_usage_becomes_the_measurement() {
        let mut anchor = ChatAnchor::default();
        anchor.sending(model("a"), request("first"));
        anchor.settle(&model("a"), &measured_reply(100, 20));
        let measured = anchor
            .measured(&model("a"))
            .expect("the round reported usage");
        assert_eq!(measured.tokens(), 120);
    }

    #[test]
    fn the_newest_round_that_reported_usage_replaces_the_measurement() {
        let mut anchor = ChatAnchor::default();
        anchor.sending(model("a"), request("first"));
        anchor.settle(&model("a"), &measured_reply(100, 20));
        anchor.sending(model("a"), request("second"));
        anchor.settle(&model("a"), &measured_reply(300, 40));
        assert_eq!(
            anchor.measured(&model("a")).map(UsageAnchor::tokens),
            Some(340)
        );
    }

    #[test]
    fn a_round_with_no_usage_keeps_the_older_measurement() {
        let mut anchor = ChatAnchor::default();
        anchor.sending(model("a"), request("first"));
        anchor.settle(&model("a"), &measured_reply(100, 20));
        anchor.sending(model("a"), request("second"));
        anchor.settle(&model("a"), &reply());
        assert_eq!(
            anchor.measured(&model("a")).map(UsageAnchor::tokens),
            Some(120),
            "a round that measured nothing leaves the older measurement"
        );
    }

    #[test]
    fn usage_with_no_round_in_flight_measures_nothing() {
        let mut anchor = ChatAnchor::default();
        anchor.sending(model("a"), request("first"));
        anchor.discard();
        anchor.settle(&model("a"), &measured_reply(100, 20));
        assert!(anchor.measured(&model("a")).is_none());
    }

    #[test]
    fn the_measurement_is_offered_only_to_the_model_that_made_it() {
        let mut anchor = ChatAnchor::default();
        anchor.sending(model("a"), request("first"));
        anchor.settle(&model("a"), &measured_reply(100, 20));
        assert_eq!(
            anchor.measured(&model("a")).map(UsageAnchor::tokens),
            Some(120),
            "an id built again from the same parts is the same model"
        );
        assert!(
            anchor.measured(&model("b")).is_none(),
            "another model's tokenizer counted these tokens"
        );
        let other_server = ModelId::new("elsewhere", "a").expect("the test id is valid");
        assert!(
            anchor.measured(&other_server).is_none(),
            "the same name on another server is another model"
        );
    }

    #[test]
    fn a_round_on_another_model_replaces_the_measurement() {
        let mut anchor = ChatAnchor::default();
        anchor.sending(model("a"), request("first"));
        anchor.settle(&model("a"), &measured_reply(100, 20));
        anchor.sending(model("b"), request("second"));
        anchor.settle(&model("b"), &measured_reply(300, 40));
        assert_eq!(
            anchor.measured(&model("b")).map(UsageAnchor::tokens),
            Some(340)
        );
        assert!(
            anchor.measured(&model("a")).is_none(),
            "the old model's measurement is gone once the new one settles"
        );
    }

    #[test]
    fn a_round_on_another_model_with_no_usage_keeps_the_older_measurement() {
        let mut anchor = ChatAnchor::default();
        anchor.sending(model("a"), request("first"));
        anchor.settle(&model("a"), &measured_reply(100, 20));
        anchor.sending(model("b"), request("second"));
        anchor.settle(&model("b"), &reply());
        assert_eq!(
            anchor.measured(&model("a")).map(UsageAnchor::tokens),
            Some(120),
            "a round that measured nothing leaves the older measurement"
        );
        assert!(anchor.measured(&model("b")).is_none());
    }

    fn top(index: usize) -> SectionPos {
        SectionPos::top(SectionIndex::new(index))
    }

    fn descend(jumper: &SectionPos, index: usize) -> JumpTarget {
        JumpTarget {
            pos: jumper.child(SectionIndex::new(index)),
            descends: true,
        }
    }

    #[test]
    fn a_new_walk_is_at_its_start() {
        assert_eq!(Walk::new(top(2)).current(), &top(2));
    }

    #[test]
    fn advancing_a_walk_moves_to_the_next_sibling_at_the_same_level() {
        let start = top(1).child(SectionIndex::FIRST);
        let mut walk = Walk::new(start.clone());
        walk.advance();
        assert_eq!(walk.current(), &start.next());
        assert_eq!(walk.current(), &top(1).child(SectionIndex::new(1)));
    }

    #[test]
    fn a_walk_descends_on_a_child_jump_and_a_pop_resumes_after_the_jumper() {
        let mut walk = Walk::new(top(1));
        walk.jump(descend(&top(1), 0));
        assert_eq!(walk.current(), &top(1).child(SectionIndex::FIRST));
        assert!(walk.pop(), "a child level pops back to its parent");
        assert_eq!(walk.current(), &top(2));
    }

    #[test]
    fn a_sibling_jump_replaces_the_walks_top_without_adding_a_level() {
        let mut walk = Walk::new(top(0));
        walk.jump(descend(&top(0), 0));
        let sibling = top(0).child(SectionIndex::new(2));
        walk.jump(JumpTarget {
            pos: sibling.clone(),
            descends: false,
        });
        assert_eq!(walk.current(), &sibling);
        assert!(walk.pop(), "the child level is still one level down");
        assert_eq!(walk.current(), &top(1));
        assert!(!walk.pop(), "the sibling jump added no level");
    }

    #[test]
    fn popping_a_walk_at_the_root_level_returns_false_and_keeps_the_position() {
        let mut walk = Walk::new(top(3));
        assert!(!walk.pop());
        assert_eq!(walk.current(), &top(3));
    }

    #[test]
    fn a_walk_unwinds_nested_descents_one_level_per_pop() {
        let mut walk = Walk::new(top(1));
        walk.jump(descend(&top(1), 0));
        walk.advance();
        let jumper = top(1).child(SectionIndex::new(1));
        walk.jump(descend(&jumper, 2));
        assert_eq!(walk.current(), &jumper.child(SectionIndex::new(2)));
        assert!(walk.pop());
        assert_eq!(walk.current(), &jumper.next());
        assert!(walk.pop());
        assert_eq!(walk.current(), &top(2));
        assert!(!walk.pop());
        assert_eq!(walk.current(), &top(2));
    }

    /// A chain of `kind` under `lineage` that admits one task at a time.
    fn chain(lineage: ChainId, kind: ChainKind) -> Chain {
        Chain::for_test(lineage, kind, NonZeroUsize::MIN)
    }

    fn call_of(parent: ChainIndex) -> ChainKind {
        ChainKind::Call { parent }
    }

    #[test]
    fn a_chain_keeps_the_frame_label_until_cleared() {
        let mut chain = chain(ChainId::root(), ChainKind::Root);
        let initial = chain.walk.current().name(chain.ctx.prompt());
        assert_eq!(initial, "Only");
        assert!(std::ptr::eq(chain.section_name(), initial));
        assert!(chain.enter_section().expect("first entry"));
        let label = chain.frame().expect("active frame").section_name();
        assert!(std::ptr::eq(chain.section_name(), label.as_ref()));
        let weak = Arc::downgrade(label);
        chain.end_section().expect("fall through");
        assert!(!chain.enter_section().expect("past the end"));
        assert_eq!(chain.section_name(), "Only");
        assert_eq!(weak.strong_count(), 1);
        chain.clear_ended();
        assert_eq!(chain.section_name(), "");
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn ended_chains_release_the_section_name_and_leave_the_live_label_visible() {
        let mut arena = ChainArena::new();
        let mut parent = chain(ChainId::root(), ChainKind::Root);
        parent.parked = Some(Parked::Simple(Blocked::Call));
        let root = arena.push(parent).expect("room for parent");
        let mut child = chain(ChainId::root().child(1), call_of(root));
        child.task = arena[root].task.clone();
        child.parked = Some(Parked::Inbox { waiting: true });
        let label: Arc<str> = Arc::from("x".repeat(1 << 20));
        let weak = Arc::downgrade(&label);
        child.entered_name = ChainLabel::Entered(label);
        let id = arena.push(child).expect("room for call");
        assert_eq!(arena.leaf_of(&arena[root].task), Some(id));
        arena[id].clear_ended();
        assert!(weak.upgrade().is_none());
        assert_eq!(arena.leaf_of(&arena[root].task), None);
        arena[root].parked = Some(Parked::Inbox { waiting: true });
        assert_eq!(arena.leaf_of(&arena[root].task), Some(root));
        assert_eq!(arena[root].section_name(), "Only");
    }

    #[test]
    fn a_chain_hands_out_child_and_entry_ids_from_separate_counters() {
        let lineage = ChainId::root().child(4);
        let mut chain = chain(lineage.clone(), ChainKind::Root);
        assert_eq!(
            chain.next_child_id().expect("a child id is left"),
            lineage.child(0)
        );
        assert_eq!(
            chain.next_entry_id().expect("an entry id is left"),
            lineage.entry(0)
        );
        assert_eq!(
            chain.next_child_id().expect("a child id is left"),
            lineage.child(1)
        );
        assert_eq!(
            chain.next_entry_id().expect("an entry id is left"),
            lineage.entry(1)
        );
    }

    #[test]
    fn each_index_a_push_hands_out_names_the_chain_it_pushed() {
        let mut arena = ChainArena::new();
        let ids: Vec<ChainIndex> = (0..3)
            .map(|n| {
                arena
                    .push(chain(ChainId::root().child(n), ChainKind::Root))
                    .expect("the arena has room")
            })
            .collect();
        assert_eq!(arena.len(), 3);
        for (n, id) in (0..).zip(&ids) {
            assert_eq!(arena[*id].lineage, ChainId::root().child(n));
        }
        let listed: Vec<ChainIndex> = arena.iter().map(|(id, _)| id).collect();
        assert_eq!(listed, ids, "the arena lists its chains in push order");
    }

    #[test]
    fn a_push_at_the_bound_fails_without_adding_a_chain() {
        let mut arena = ChainArena::new();
        arena.set_max_for_test(1);
        let first = arena
            .push(chain(ChainId::root(), ChainKind::Root))
            .expect("the first chain fits");
        assert!(
            arena
                .push(chain(ChainId::root().child(0), ChainKind::Root))
                .is_err()
        );
        assert_eq!(arena.len(), 1);
        assert_eq!(arena[first].lineage, ChainId::root());
    }

    #[test]
    fn the_message_label_uses_the_latest_parked_chain_outside_a_call_wait() {
        let mut arena = ChainArena::new();
        let mut add = |id, parked| {
            let mut c = chain(
                ChainId::root().child(id),
                ChainKind::Task {
                    owner: ChainIndex(0),
                },
            );
            c.parked = parked;
            arena.push(c).expect("the arena has room")
        };
        let older = add(1, Some(Parked::Inbox { waiting: true }));
        let latest = add(1, Some(Parked::Simple(Blocked::Chat)));
        add(1, Some(Parked::Simple(Blocked::Call)));
        add(1, None);
        let other = add(2, Some(Parked::Inbox { waiting: true }));
        assert_eq!(arena.leaf_of(&arena[older].task), Some(latest));
        assert_eq!(arena.leaf_of(&arena[other].task), Some(other));
        arena[latest].parked = None;
        assert_eq!(arena.leaf_of(&arena[older].task), Some(older));
        arena[older].parked = None;
        assert_eq!(arena.leaf_of(&arena[older].task), None);
    }

    #[test]
    fn inbox_waiters_borrow_each_waiting_task_once_in_numeric_order() {
        let mut arena = ChainArena::new();
        let mut add = |id, waiting| {
            let mut c = chain(
                ChainId::root().child(id),
                ChainKind::Task {
                    owner: ChainIndex(0),
                },
            );
            c.parked = Some(Parked::Inbox { waiting });
            arena.push(c).expect("the arena has room")
        };
        let ten = add(10, true);
        add(1, false);
        let two = add(2, true);
        let other_two = add(2, true);

        let tasks = arena.inbox_waiters();
        assert_eq!(tasks.len(), 2);
        assert!(
            [two, other_two]
                .iter()
                .any(|i| std::ptr::eq(tasks[0], &raw const arena[*i].task))
        );
        assert!(std::ptr::eq(tasks[1], &raw const arena[ten].task));
    }

    #[test]
    fn call_children_lists_only_the_parents_own_call_children() {
        let mut arena = ChainArena::new();
        let mut push = |lineage: ChainId, kind: ChainKind| {
            arena
                .push(chain(lineage, kind))
                .expect("the arena has room")
        };
        let root = ChainId::root();
        let walk = push(root.clone(), ChainKind::Root);
        let first = push(root.child(0), call_of(walk));
        push(root.child(1), ChainKind::Task { owner: walk });
        let grandchild = push(root.child(0).child(0), call_of(first));
        let second = push(root.child(2), call_of(walk));
        let children: Vec<ChainIndex> = arena.call_children(walk).collect();
        assert_eq!(
            children,
            [first, second],
            "a task and a grandchild are not listed"
        );
        let children: Vec<ChainIndex> = arena.call_children(first).collect();
        assert_eq!(children, [grandchild]);
    }
}
