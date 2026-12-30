//! The task arena, the `spawn` arm, the wait, inspection, note,
//! concurrency, cancel, and timer arms, and the chain-end task rules.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use runvil_engine_types::event::Event;
use runvil_engine_types::ids::{AbandonReason, Provenance, TaskId};
use runvil_lua::{Answer, Blocked, LibraryKey, NonEmpty, TaskDelivery, TaskPhase, TaskStatus};
use runvil_types::{Error, ErrorCode, place};
use runvil_vfs::detail::ClockSnapshot;
use runvil_vfs::{Access, ExecId, ScopeHandle};

use super::admission::{ChainTree, SpawnRecord};
use super::chain::{ChainKind, Parked};
use super::{ChainIndex, Continuation, Scheduler, prompt_origin};
use crate::execute::run::{Effect, EffectId};
use crate::execute::section_context::TaskSeed;
use crate::{Result, error};

/// Where a task's work runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TaskBacking {
    /// A chain in the arena: every spawned task.
    Chain {
        /// The backing chain.
        chain: ChainIndex,
        /// The task's happens-before identity.
        exec: ExecId,
    },
    /// An in-flight leaf effect: the internal timer behind a wait's
    /// timeout, never author-visible, with no identity to join.
    Effect(EffectId),
}

/// One task's lifecycle state as its entry holds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EntryState {
    /// The backing chain or request is live and running.
    Running,
    /// The backing chain is live and idle after a reply.
    Idle { since: u64 },
    /// The backing chain or request ended and left its outcome.
    Ended,
    /// The owner canceled the task.
    Canceled,
    /// The owner ended while the task was live, so the Engine ended it.
    Abandoned,
}

impl EntryState {
    /// True while the task's backing chain or request is still live,
    /// running or idle.
    pub(super) fn is_live(&self) -> bool {
        matches!(self, EntryState::Running | EntryState::Idle { .. })
    }
}

/// The result a task leaves for its owner's waits, held apart from whether
/// the task still runs.
#[derive(Debug)]
pub(super) enum Outcome {
    /// The task has published no result: it has neither replied nor
    /// ended.
    Unpublished,
    /// A result no wait has taken: the task's latest reply, its backing
    /// chain's final text or failure, or an empty text for a fired timer.
    Waiting(Result<String>),
    /// A wait took the task's latest result.
    Delivered { ok: bool },
}

/// One task's lifecycle state, with whether it ended well once it has
/// ended, for test assertions.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TaskState {
    /// The backing chain or request is live and running.
    Running,
    /// The backing chain is live and idle after a reply, waiting on its
    /// inbox.
    Idle,
    /// The backing chain or request ended; its outcome waits in the entry.
    Done { ok: bool },
    /// The owner took the outcome through a wait.
    Delivered { ok: bool },
    /// The owner canceled the task.
    Canceled,
    /// The owner ended while the task was live, so the Engine ended it.
    Abandoned,
}

/// One task's entry in the arena.
#[derive(Debug)]
pub(super) struct TaskEntry {
    /// Where the task's work runs.
    pub(super) backing: TaskBacking,
    /// The chain that owns the task: its spawner.
    pub(super) owner: ChainIndex,
    /// The worker's section name. Internal timers have no section.
    target: String,
    /// The task's lifecycle state.
    pub(super) state: EntryState,
    /// The result the task left for its owner's waits.
    pub(super) outcome: Outcome,
    /// The latest progress note published through `tasks.note` from inside
    /// the task, reported by `tasks.status`.
    pub(super) note: Option<String>,
    /// The prompt line of the author's call that spawned the task.
    pub(super) spawn_line: Option<NonZeroU32>,
    /// The happens-before clock snapshot captured when a live task called
    /// `tasks.reply`.
    pub(super) reply_clock: Option<ClockSnapshot>,
}

impl TaskEntry {
    /// Timers report under a shared label, independent of their task id.
    fn report_target(&self) -> &str {
        match self.backing {
            TaskBacking::Chain { .. } => &self.target,
            TaskBacking::Effect(_) => "timer",
        }
    }

    /// True for an entry the author never sees: the effect-backed timer
    /// behind a timed wait.
    fn is_internal(&self) -> bool {
        matches!(self.backing, TaskBacking::Effect(_))
    }

    /// True while the task is idle after a reply.
    pub(super) fn is_idle(&self) -> bool {
        matches!(self.state, EntryState::Idle { .. })
    }

    /// What `tasks.ready` reports: true once the task has ended, delivered
    /// or not, and while a result it published waits undelivered.
    pub(super) fn is_ready(&self) -> bool {
        !self.state.is_live() || matches!(self.outcome, Outcome::Waiting(_))
    }

    /// The phase `tasks.status` reports: a delivered task reads `done`,
    /// since delivery is the owner's bookkeeping, not a lifecycle change,
    /// and an idle task reads `running`, since it is live.
    pub(super) fn phase(&self) -> TaskPhase {
        match self.state {
            EntryState::Running | EntryState::Idle { .. } => TaskPhase::Running {
                section: None,
                blocked: None,
            },
            EntryState::Canceled => TaskPhase::Canceled,
            EntryState::Abandoned => TaskPhase::Abandoned,
            EntryState::Ended => {
                let ok = match &self.outcome {
                    Outcome::Waiting(outcome) => outcome.is_ok(),
                    Outcome::Delivered { ok } => *ok,
                    Outcome::Unpublished => false,
                };
                TaskPhase::Done { ok }
            }
        }
    }

    /// The state with whether the task ended well, as test suites read it.
    #[cfg(test)]
    pub(super) fn view(&self) -> TaskState {
        match self.state {
            EntryState::Running => TaskState::Running,
            EntryState::Idle { .. } => TaskState::Idle,
            EntryState::Canceled => TaskState::Canceled,
            EntryState::Abandoned => TaskState::Abandoned,
            EntryState::Ended => match &self.outcome {
                Outcome::Waiting(outcome) => TaskState::Done {
                    ok: outcome.is_ok(),
                },
                Outcome::Delivered { ok } => TaskState::Delivered { ok: *ok },
                Outcome::Unpublished => TaskState::Done { ok: false },
            },
        }
    }
}

/// How a live task ends before its own chain or request does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stop {
    /// The owner canceled the task.
    Canceled,
    /// The owner ended while the task was live.
    #[cfg(test)]
    Abandoned,
}

/// Cleanup to run after releasing the mutable borrow of the task arena.
/// Only author tasks need a path for reporting or a leak diagnostic.
enum Abandoned {
    Task {
        task: TaskId,
        idle: bool,
        backing: TaskBacking,
    },
    Timer(EffectId),
}

/// The task arena: one entry per task the run has started, keyed by the
/// task's id.
#[derive(Default)]
pub(super) struct TaskArena {
    /// Ids order as paths, and one owner's tasks are its direct children,
    /// so one owner's entries iterate in spawn order.
    entries: BTreeMap<TaskId, TaskEntry>,
    /// The `since` stamp the next task to go idle takes.
    next_idle: u64,
    #[cfg(test)]
    cleanup_scans: std::cell::Cell<usize>,
}

impl TaskArena {
    /// Registers a running task that `owner` started over `backing`,
    /// reporting under `target`, by the call on `spawn_line`.
    pub(super) fn insert(
        &mut self,
        task: TaskId,
        backing: TaskBacking,
        owner: ChainIndex,
        target: String,
        spawn_line: Option<NonZeroU32>,
    ) {
        let entry = TaskEntry {
            backing,
            owner,
            target,
            state: EntryState::Running,
            outcome: Outcome::Unpublished,
            note: None,
            spawn_line,
            reply_clock: None,
        };
        self.entries.insert(task, entry);
    }

    /// Registers an internal timer without allocating a section name.
    fn insert_timer(&mut self, task: TaskId, effect: EffectId, owner: ChainIndex) {
        self.insert(
            task,
            TaskBacking::Effect(effect),
            owner,
            String::new(),
            None,
        );
    }

    /// The entry of an author-visible task `caller` owns, or a
    /// `TaskNotOwned` failure that distinguishes a nonexistent id from a
    /// task owned by another chain or an internal timer.
    pub(super) fn owned(&self, caller: ChainIndex, task: &TaskId) -> Result<&TaskEntry> {
        match self.entries.get(task) {
            Some(entry) if entry.owner == caller && !entry.is_internal() => Ok(entry),
            Some(_) => Err(error::make_task_not_owned_error(task)),
            None => Err(error::make_task_not_found_error(task)),
        }
    }

    /// The entry of an internal effect-backed timer `caller` owns.
    pub(super) fn owned_timer(&self, caller: ChainIndex, task: &TaskId) -> Result<&TaskEntry> {
        match self.entries.get(task) {
            Some(entry) if entry.owner == caller && entry.is_internal() => Ok(entry),
            Some(_) => Err(error::make_task_not_owned_error(task)),
            None => Err(error::make_task_not_found_error(task)),
        }
    }

    /// The entry of an author-visible task `caller` owns or runs inside.
    pub(super) fn visible(
        &self,
        caller: ChainIndex,
        caller_task: &TaskId,
        task: &TaskId,
    ) -> Result<&TaskEntry> {
        match self.entries.get(task) {
            Some(entry)
                if !entry.is_internal() && (entry.owner == caller || caller_task == task) =>
            {
                Ok(entry)
            }
            Some(_) => Err(error::make_task_not_owned_error(task)),
            None => Err(error::make_task_not_found_error(task)),
        }
    }

    /// The live tasks `owner` owns that an author can see, in spawn order;
    /// an internal timer is never listed.
    pub(super) fn live_author_tasks(&self, owner: ChainIndex) -> Vec<TaskId> {
        self.entries
            .iter()
            .filter(move |(_, entry)| {
                entry.owner == owner && entry.state.is_live() && !entry.is_internal()
            })
            .map(|(task, _)| task.clone())
            .collect()
    }

    /// Stops every live task `owner` owns and returns cleanup in spawn order.
    fn abandon_live(&mut self, owner: ChainIndex) -> Vec<Abandoned> {
        #[cfg(test)]
        self.cleanup_scans.update(|count| count + 1);
        let mut stopped = Vec::new();
        for (task, entry) in &mut self.entries {
            if entry.owner == owner && entry.state.is_live() {
                stopped.push(match entry.backing {
                    TaskBacking::Chain { .. } => Abandoned::Task {
                        task: task.clone(),
                        idle: entry.is_idle(),
                        backing: entry.backing,
                    },
                    TaskBacking::Effect(effect) => Abandoned::Timer(effect),
                });
                entry.state = EntryState::Abandoned;
                entry.outcome = Outcome::Unpublished;
                entry.reply_clock = None;
            }
        }
        stopped
    }

    /// Validates a wait set and returns the index of its first member in set
    /// order that a wait takes at once, or `None` when no member has a result
    /// for it yet.
    pub(super) fn first_deliverable(
        &self,
        caller: ChainIndex,
        tasks: &[TaskId],
    ) -> Result<Option<usize>> {
        let mut first = None;
        for (index, task) in tasks.iter().enumerate() {
            let entry = self.owned(caller, task)?;
            match (entry.state, &entry.outcome) {
                (EntryState::Ended | EntryState::Idle { .. }, Outcome::Delivered { .. }) => {
                    return Err(error::make_task_consumed_error(task));
                }
                (EntryState::Canceled, _) | (_, Outcome::Waiting(_)) if first.is_none() => {
                    first = Some(index);
                }
                _ => {}
            }
        }
        Ok(first)
    }

    /// Moves a live task to `Ended`, holding `outcome`, and returns its
    /// entry.
    pub(super) fn complete(
        &mut self,
        task: &TaskId,
        outcome: Result<String>,
    ) -> Option<&TaskEntry> {
        let entry = self.entries.get_mut(task)?;
        if !entry.state.is_live() {
            return None;
        }
        entry.state = EntryState::Ended;
        entry.outcome = Outcome::Waiting(outcome);
        entry.reply_clock = None;
        Some(entry)
    }

    /// Publishes `text` as a running task's latest result, snapshots its
    /// reply clock when `scope` is present, and returns its owner.
    pub(super) fn reply(
        &mut self,
        task: &TaskId,
        text: String,
        scope: Option<&ScopeHandle>,
    ) -> Option<ChainIndex> {
        let entry = self.entries.get_mut(task)?;
        if entry.state != EntryState::Running {
            return None;
        }
        entry.outcome = Outcome::Waiting(Ok(text));
        let exec = match entry.backing {
            TaskBacking::Chain { exec, .. } => Some(exec),
            TaskBacking::Effect(_) => None,
        };
        entry.reply_clock = scope
            .zip(exec)
            .and_then(|(scope, exec)| runvil_vfs::detail::snapshot_scope(scope, exec));
        Some(entry.owner)
    }

    /// Takes any clock snapshot captured at the task's waiting `tasks.reply`.
    pub(super) fn take_reply_clock(&mut self, task: &TaskId) -> Option<ClockSnapshot> {
        self.entries.get_mut(task)?.reply_clock.take()
    }

    /// Moves a running task to `Idle`, idle since after every task that
    /// went idle before it.
    pub(super) fn idle(&mut self, task: &TaskId) {
        let Some(entry) = self.entries.get_mut(task) else {
            return;
        };
        if entry.state == EntryState::Running {
            entry.state = EntryState::Idle {
                since: self.next_idle,
            };
            self.next_idle += 1;
        }
    }

    /// Moves an idle task back to `Running`, as its owner's message
    /// resumes its reply, and reports whether it was idle.
    pub(super) fn wake(&mut self, task: &TaskId) -> bool {
        match self.entries.get_mut(task) {
            Some(entry) if entry.is_idle() => {
                entry.state = EntryState::Running;
                true
            }
            _ => false,
        }
    }

    /// The task the idle cap closes once more than `cap` tasks are idle.
    pub(super) fn idle_longest_past<'a>(
        &self,
        cap: NonZeroUsize,
        except: &TaskId,
        task_of: impl Fn(ChainIndex) -> Cow<'a, TaskId>,
    ) -> Option<TaskId> {
        let idle = self
            .entries
            .iter()
            .filter_map(|(task, entry)| match entry.state {
                EntryState::Idle { since } => Some((since, task)),
                _ => None,
            });
        // Probe for the first task past the cap without storing idle paths.
        idle.clone().nth(cap.get())?;
        let mut owning = BTreeSet::new();
        for entry in self.entries.values().filter(|entry| entry.state.is_live()) {
            owning.insert(task_of(entry.owner));
        }
        idle.filter(|(_, task)| *task != except)
            .min_by_key(|(since, task)| (owning.contains(*task), *since))
            .map(|(_, task)| task.clone())
    }

    /// Closes an idle task for the idle cap.
    pub(super) fn close(&mut self, task: &TaskId) -> Option<TaskBacking> {
        let entry = self.entries.get_mut(task)?;
        if !entry.is_idle() {
            return None;
        }
        entry.state = EntryState::Ended;
        entry.reply_clock = None;
        Some(entry.backing)
    }

    /// Takes a task's waiting outcome as its delivery.
    pub(super) fn take_delivery(&mut self, task: &TaskId) -> Result<String> {
        let Some(entry) = self.entries.get_mut(task) else {
            return Err(error::make_internal_error("a delivered task has an entry"));
        };
        match entry.state {
            EntryState::Canceled => return Err(error::make_task_canceled_error(task)),
            EntryState::Abandoned => {
                return Err(error::make_internal_error(
                    "an abandoned task's owner ended, so no wait can deliver it",
                ));
            }
            EntryState::Running | EntryState::Idle { .. } | EntryState::Ended => {}
        }
        let Outcome::Waiting(outcome) = &mut entry.outcome else {
            return Err(error::make_internal_error(
                "only a published, undelivered outcome is delivered",
            ));
        };
        let outcome = std::mem::replace(outcome, Ok(String::new()));
        entry.outcome = Outcome::Delivered {
            ok: outcome.is_ok(),
        };
        outcome
    }

    /// Stops a live task: its entry moves to `Canceled` or `Abandoned`.
    pub(super) fn stop(&mut self, task: &TaskId, stop: Stop) -> Option<TaskBacking> {
        let entry = self.entries.get_mut(task)?;
        if !entry.state.is_live() {
            return None;
        }
        entry.state = match stop {
            Stop::Canceled => EntryState::Canceled,
            #[cfg(test)]
            Stop::Abandoned => EntryState::Abandoned,
        };
        entry.outcome = Outcome::Unpublished;
        entry.reply_clock = None;
        Some(entry.backing)
    }

    /// The owners of every live task, internal timers included, each once,
    /// in ascending arena order.
    pub(super) fn live_owners(&self) -> Vec<ChainIndex> {
        let mut owners: Vec<ChainIndex> = self
            .entries
            .values()
            .filter(|entry| entry.state.is_live())
            .map(|entry| entry.owner)
            .collect();
        owners.sort_unstable_by_key(|owner| owner.index());
        owners.dedup();
        owners
    }

    /// Records `text` as `task`'s latest note.
    pub(super) fn set_note(&mut self, task: &TaskId, text: String) {
        if let Some(entry) = self.entries.get_mut(task) {
            entry.note = Some(text);
        }
    }

    /// The happens-before identity of every task `owner` owns, ended or
    /// not; an internal timer has none.
    pub(super) fn execs_owned_by(&self, owner: ChainIndex) -> impl Iterator<Item = ExecId> + '_ {
        #[cfg(test)]
        self.cleanup_scans.update(|count| count + 1);
        self.entries
            .values()
            .filter(move |entry| entry.owner == owner)
            .filter_map(|entry| match entry.backing {
                TaskBacking::Chain { exec, .. } => Some(exec),
                TaskBacking::Effect(_) => None,
            })
    }

    /// `task`'s happens-before identity, or `None` for an internal timer
    /// and for an id with no entry.
    pub(super) fn exec_of(&self, task: &TaskId) -> Option<ExecId> {
        match self.entries.get(task)?.backing {
            TaskBacking::Chain { exec, .. } => Some(exec),
            TaskBacking::Effect(_) => None,
        }
    }

    /// The chain that owns `task`.
    pub(super) fn owner_of(&self, task: &TaskId) -> Option<ChainIndex> {
        self.entries.get(task).map(|entry| entry.owner)
    }

    /// The chain that owns `task` and the section `task` reports under.
    pub(super) fn owner_and_target(&self, task: &TaskId) -> Option<(ChainIndex, &str)> {
        let entry = self.entries.get(task)?;
        Some((entry.owner, entry.report_target()))
    }

    /// The section `task`'s observations report under.
    pub(super) fn target_of(&self, task: &TaskId) -> Option<&str> {
        self.entries.get(task).map(TaskEntry::report_target)
    }

    /// The prompt line of the call that spawned `task`, when known.
    pub(super) fn spawn_line_of(&self, task: &TaskId) -> Option<NonZeroU32> {
        self.entries.get(task)?.spawn_line
    }

    /// `task`'s state, or `None` when no task with that id was started.
    #[cfg(test)]
    pub(super) fn state_of(&self, task: &TaskId) -> Option<TaskState> {
        self.entries.get(task).map(TaskEntry::view)
    }
}

impl Scheduler {
    /// Dispatches a `spawn` request: constructs the task's chain, registers
    /// its entry, and resumes the spawner with the task's id.
    pub(in crate::execute::scheduler) fn dispatch_spawn(
        &mut self,
        id: ChainIndex,
        target: &str,
        args: Option<serde_json::Value>,
        seed: TaskSeed,
        var: Arc<serde_json::Value>,
        from: Option<&LibraryKey>,
    ) -> Result<()> {
        let prepared: Result<(TaskId, ChainIndex, SpawnRecord)> = (|| {
            let chain = &self.chains[id];
            let depth = chain.call_depth.deeper()?;
            let spawner_section = chain.section_name().to_owned();
            let spawn_line = chain.frame()?.vm().call_line();
            let has_own_args = args.is_some();
            let child_concurrency = chain.concurrency;
            let model = chain.current_model()?;
            let spawner_access = Arc::clone(chain.access()?);
            let resolved = chain.resolve_chain_target(target, from)?;
            let prompt = chain.ctx.prompt();
            let worker = resolved.pos.section(prompt).ok_or_else(|| {
                error::make_internal_error("a resolved worker is absent from its slice")
            })?;
            let worker_name = worker.name().to_owned();
            let origin = prompt_origin(prompt, &worker_name, worker.blocks());
            let access = self
                .run_scope()?
                .spawn(&spawner_access, origin)
                .map_err(|cause| error::make_files_error(&cause))?;
            let exec = access.id();
            let parent = &mut self.chains[id];
            let lineage = parent.next_child_id()?;
            let task = TaskId::from(lineage.clone());
            let child_ctx = parent.ctx.with_task(task.clone(), args);
            let child = self.start_chain(
                lineage,
                child_ctx,
                model,
                Arc::new(access),
                resolved.pos,
                ChainKind::Task,
                var,
                depth,
                child_concurrency,
            )?;
            let spawned = &mut self.chains[child];
            spawned.seed = seed;
            spawned.parked = Some(Parked::Simple(Blocked::Queued));
            self.tasks.insert(
                task.clone(),
                TaskBacking::Chain { chain: child, exec },
                id,
                worker_name,
                spawn_line,
            );
            Ok((
                task,
                child,
                SpawnRecord {
                    has_own_args,
                    section: spawner_section,
                },
            ))
        })();
        match prepared {
            Ok((task, child, record)) => {
                let tree = ChainTree {
                    chains: &self.chains,
                    tasks: &self.tasks,
                };
                self.admission.enqueue_spawn(child, &tree, record);
                self.answer_inline(id, Ok(Answer::Spawn(task)))
            }
            Err(error) => self.answer_inline(id, Err(error)),
        }
    }

    /// Dispatches a `join_any` request.
    pub(super) fn dispatch_join_any(
        &mut self,
        id: ChainIndex,
        tasks: NonEmpty<TaskId>,
        timer: Option<TaskId>,
    ) -> Result<()> {
        match self.tasks.first_deliverable(id, &tasks) {
            Ok(Some(index)) => {
                let task = tasks.into_vec().swap_remove(index);
                let delivery = self.deliver(task);
                self.answer_inline(id, Ok(Answer::JoinAny(delivery)))
            }
            Ok(None) => {
                let mut wait_set = tasks.into_vec();
                if let Some(timer) = timer {
                    let entry = match self.tasks.owned_timer(id, &timer) {
                        Ok(entry) => entry,
                        Err(error) => return self.answer_inline(id, Err(error)),
                    };
                    if entry.state == EntryState::Canceled {
                        return self.answer_inline(id, Err(Error::canceled()));
                    }
                    if matches!(entry.outcome, Outcome::Waiting(_)) {
                        let delivery = self.deliver(timer);
                        return self.answer_inline(id, Ok(Answer::JoinAny(delivery)));
                    }
                    wait_set.push(timer);
                }
                let waits_on_tasks = wait_set
                    .iter()
                    .any(|task| self.tasks.exec_of(task).is_some());
                self.chains[id].parked = Some(Parked::Tasks(wait_set));
                let tree = ChainTree {
                    chains: &self.chains,
                    tasks: &self.tasks,
                };
                self.admission.park(id, &tree, waits_on_tasks);
                Ok(())
            }
            Err(error) => self.answer_inline(id, Err(error)),
        }
    }

    /// Delivers a task's waiting result to its owner.
    pub(super) fn deliver(&mut self, task: TaskId) -> TaskDelivery {
        let reply_clock = self.tasks.take_reply_clock(&task);
        if let Some(owner) = self.tasks.owner_of(&task) {
            if let Some(snapshot) = reply_clock {
                self.join_task_snapshot(owner, &snapshot);
            } else {
                self.join_task(owner, &task);
            }
        }
        let outcome = self.tasks.take_delivery(&task);
        TaskDelivery { task, outcome }
    }

    /// A reply or completion needs an owned ID only when it answers a wait.
    pub(super) fn wake_waiter(&mut self, owner: ChainIndex, child: ChainIndex) -> Result<()> {
        if !self.chains.end_wait_for_chain(owner, child) {
            return Ok(());
        }
        let delivery = self.deliver(self.chains[child].task.clone());
        self.wake_from_wait(owner, Ok(Answer::JoinAny(delivery)))
    }

    /// Reads one task's status.
    pub(super) fn task_status(&self, id: ChainIndex, task: &TaskId) -> Result<TaskStatus> {
        let entry = self.tasks.visible(id, &self.chains[id].task, task)?;
        let mut status = TaskStatus {
            target: entry.target.clone(),
            state: entry.phase(),
            turns: 0,
            tasks: Vec::new(),
            depth: 0,
            note: entry.note.clone(),
        };
        if let TaskBacking::Chain { chain: backing, .. } = entry.backing {
            let chain = &self.chains[backing];
            status.turns = chain.ctx.turns().load(Ordering::Relaxed);
            status.depth = u32::try_from(chain.call_depth.get()).unwrap_or(u32::MAX);
            if entry.state.is_live() {
                let reader = if entry.is_idle() {
                    self.chains.inbox_reader(task)
                } else {
                    None
                };
                let position = &self.chains[reader.unwrap_or(backing)];
                let section = position
                    .entered
                    .is_some()
                    .then(|| position.section_name().to_owned());
                status.state = TaskPhase::Running {
                    section,
                    blocked: position.blocked(),
                };
                status.tasks = self.tasks.live_author_tasks(backing);
            }
        }
        Ok(status)
    }

    /// Dispatches a `concurrency` request.
    pub(super) fn dispatch_concurrency(
        &mut self,
        id: ChainIndex,
        limit: Option<NonZeroU64>,
    ) -> Result<()> {
        let effective = if let Some(limit) = limit {
            let tree = ChainTree {
                chains: &self.chains,
                tasks: &self.tasks,
            };
            let parent_limit = match tree.enclosing(id) {
                Some(parent) => tree.limit(parent),
                None => self.ctx.limits().max_concurrency,
            };
            let limit = NonZeroUsize::try_from(limit).unwrap_or(NonZeroUsize::MAX);
            let effective = limit.min(parent_limit);
            self.chains[id].concurrency = effective;
            self.admission.set_limit(id, effective);
            effective
        } else {
            self.chains[id].concurrency
        };
        self.answer_inline(id, Ok(Answer::Concurrency(effective.get())))
    }

    /// Cancels a live task `caller` owns.
    pub(super) fn cancel_task(&mut self, caller: ChainIndex, task: &TaskId) -> Result<()> {
        self.tasks.owned(caller, task)?;
        if let Some(backing) = self.tasks.stop(task, Stop::Canceled) {
            self.end_backing(backing, Cow::Borrowed(task), |section, provenance, task| {
                Event::TaskCanceled {
                    section,
                    provenance,
                    task,
                }
            });
        }
        Ok(())
    }

    /// Cancels an internal timeout timer `caller` owns.
    pub(super) fn cancel_timer(&mut self, caller: ChainIndex, task: &TaskId) -> Result<()> {
        self.tasks.owned_timer(caller, task)?;
        if let Some(TaskBacking::Effect(effect)) = self.tasks.stop(task, Stop::Canceled) {
            self.abort_effect(effect);
        }
        Ok(())
    }

    /// Allocates an internal timer under `id`, issues the sleep effect, and
    /// registers its effect-backed task entry.
    pub(super) fn prepare_timer(&mut self, id: ChainIndex, duration: Duration) -> Result<TaskId> {
        let task = TaskId::from(self.chains[id].next_child_id()?);
        let effect = self
            .issue(
                id,
                Effect::Timer { duration },
                Continuation::Timer(task.clone()),
            )
            .ok_or_else(error::make_stamp_limit_error)?;
        self.tasks.insert_timer(task.clone(), effect, id);
        Ok(task)
    }

    /// Applies a timer's firing.
    pub(super) fn fire_timer(&mut self, task: &TaskId) -> Result<()> {
        let Some(entry) = self.tasks.complete(task, Ok(String::new())) else {
            return Err(error::make_internal_error("a fired timer has a live entry"));
        };
        let owner = entry.owner;
        self.wake_waiter_for_timer(owner, task, true)
    }

    /// Applies a dropped timer.
    pub(super) fn drop_timer(&mut self, task: &TaskId) -> Result<()> {
        let Some(owner) = self.tasks.owner_of(task) else {
            return Ok(());
        };
        if self.tasks.stop(task, Stop::Canceled).is_none() {
            return Ok(());
        }
        if self.ctx.cancel().is_canceled() {
            return Ok(());
        }
        self.wake_waiter_for_timer(owner, task, false)
    }

    /// Run recovery immediately, leaving released slots for normal admission.
    fn wake_waiter_for_timer(
        &mut self,
        owner: ChainIndex,
        task: &TaskId,
        fired: bool,
    ) -> Result<()> {
        if self.chains[owner].end_wait_for(task) {
            let answer = if fired {
                Ok(Answer::JoinAny(self.deliver(task.clone())))
            } else {
                Err(Error::canceled())
            };
            return self.answer_inline(owner, answer);
        }
        // Between join rounds keep the member answer already delivered.
        // The next round observes the timer's terminal state.
        if matches!(
            self.chains[owner].parked,
            Some(Parked::Simple(Blocked::Queued))
        ) && self.admission.take_resuming(owner)
        {
            self.chains[owner].parked = None;
            self.ready.push_back(owner);
        }
        Ok(())
    }

    /// Applies a task chain's end to its entry.
    pub(super) fn complete_task(&mut self, id: ChainIndex, outcome: Result<String>) -> Result<()> {
        let succeeded = outcome.is_ok();
        let owner = {
            let chain = &self.chains[id];
            let Some(entry) = self.tasks.complete(&chain.task, outcome) else {
                return Err(error::make_internal_error(
                    "a task chain's end implies its entry",
                ));
            };
            let owner = entry.owner;
            chain
                .ctx
                .emitter()
                .emit(&entry.target, |section, provenance| {
                    let task = chain.task.clone();
                    if succeeded {
                        Event::TaskSucceeded {
                            section,
                            provenance,
                            task,
                        }
                    } else {
                        Event::TaskFailed {
                            section,
                            provenance,
                            task,
                        }
                    }
                });
            self.inboxes.discard(&chain.task);
            owner
        };
        self.wake_waiter(owner, id)
    }

    /// Holds the run to its idle cap once `replied` went idle.
    pub(super) fn close_past_idle_cap(&mut self, id: ChainIndex) {
        let replied = &self.chains[id].task;
        let cap = self.ctx.limits().max_idle_tasks;
        let Some(task) = self.tasks.idle_longest_past(cap, replied, |owner| {
            Cow::Borrowed(&self.chains[owner].task)
        }) else {
            return;
        };
        let Some(backing) = self.tasks.close(&task) else {
            return;
        };
        tracing::debug!(
            closed = %task,
            %replied,
            max_idle_tasks = cap.get(),
            "idle cap closed an idle task, its latest reply its result"
        );
        let chains: Vec<ChainIndex> = self
            .chains
            .iter()
            .filter(|(_, chain)| chain.task == task)
            .map(|(id, _)| id)
            .collect();
        for chain in chains.into_iter().rev() {
            self.abandon_owned_tasks(chain, AbandonReason::OwnerReturned);
        }
        self.end_backing(backing, Cow::Owned(task), |section, provenance, task| {
            Event::TaskSucceeded {
                section,
                provenance,
                task,
            }
        });
    }

    /// Applies the chain-end rules for tasks to `owner`'s `outcome`.
    pub(super) fn settle_owned_tasks<T>(
        &mut self,
        owner: ChainIndex,
        outcome: Result<T>,
    ) -> Result<T> {
        let reason = match &outcome {
            Ok(_) => AbandonReason::OwnerReturned,
            Err(error) if error.code == ErrorCode::ToolLoopExhausted => {
                AbandonReason::ToolLoopExhausted
            }
            Err(_) => AbandonReason::OwnerFailed,
        };
        let leaked = self.finish_owned_tasks(owner, reason, outcome.is_ok());
        match outcome {
            Ok(_) if !leaked.is_empty() => {
                let line = leaked
                    .first()
                    .and_then(|task| self.tasks.spawn_line_of(task));
                Err(place(
                    error::make_tasks_live_error(&leaked),
                    self.chains[owner].ctx.prompt().file(),
                    line,
                ))
            }
            outcome => outcome,
        }
    }

    /// Joins `task` into `owner`.
    pub(super) fn join_task(&self, owner: ChainIndex, task: &TaskId) {
        let Some(exec) = self.tasks.exec_of(task) else {
            return;
        };
        let Ok(access) = self.chains[owner].access() else {
            return;
        };
        if let Some(scope) = &self.scope {
            scope.join(access.id(), exec);
        }
    }

    /// Merges a reply-time clock snapshot into `owner`'s access.
    pub(super) fn join_task_snapshot(&self, owner: ChainIndex, snapshot: &ClockSnapshot) {
        let Ok(access) = self.chains[owner].access() else {
            return;
        };
        if let Some(scope) = &self.scope {
            runvil_vfs::detail::join_snapshot(scope, access.id(), snapshot);
        }
    }

    /// Spawns and timers both reserve a child id before registration.
    /// Calls and executes reserve one too, so only zero is conclusive.
    fn may_own_tasks(&self, owner: ChainIndex) -> bool {
        self.chains[owner].next_child != 0
    }

    /// Joins every task `owner` owns into `access`.
    pub(super) fn join_owned_tasks(&self, owner: ChainIndex, access: &Access) {
        let Some(scope) = &self.scope else {
            return;
        };
        if !self.may_own_tasks(owner) {
            return;
        }
        for exec in self.tasks.execs_owned_by(owner) {
            scope.join(access.id(), exec);
        }
    }

    /// Ends every live task `owner` owns because `owner` is ending.
    pub(super) fn abandon_owned_tasks(&mut self, owner: ChainIndex, reason: AbandonReason) {
        self.finish_owned_tasks(owner, reason, false);
    }

    /// Only a successful return can turn live children into a diagnostic.
    fn finish_owned_tasks(
        &mut self,
        owner: ChainIndex,
        reason: AbandonReason,
        collect_leaks: bool,
    ) -> Vec<TaskId> {
        if !self.may_own_tasks(owner) {
            return Vec::new();
        }
        let mut leaked = Vec::new();
        for stopped in self.tasks.abandon_live(owner) {
            match stopped {
                Abandoned::Timer(effect) => self.abort_effect(effect),
                Abandoned::Task {
                    task,
                    idle,
                    backing,
                } => {
                    let abandoned = |section, provenance, task| Event::TaskAbandoned {
                        section,
                        provenance,
                        task,
                        reason,
                    };
                    if collect_leaks && !idle {
                        if self.end_backing(backing, Cow::Borrowed(&task), abandoned) {
                            leaked.push(task);
                        }
                    } else {
                        self.end_backing(backing, Cow::Owned(task), abandoned);
                    }
                }
            }
        }
        leaked
    }

    /// Ends the backing of a task the arena just stopped or closed.
    /// Move an owned ID into the event. Borrow when the caller still
    /// needs the ID, copying only if the event is actually stamped.
    pub(super) fn end_backing(
        &mut self,
        backing: TaskBacking,
        task: Cow<'_, TaskId>,
        terminal: impl FnOnce(String, Provenance, TaskId) -> Event,
    ) -> bool {
        let chain = match backing {
            TaskBacking::Chain { chain, .. } => chain,
            TaskBacking::Effect(effect) => {
                self.abort_effect(effect);
                return false;
            }
        };
        let admitted = !self.admission.is_queued(chain);
        self.inboxes.discard(&self.chains[chain].task);
        self.abort_subtree(chain);
        if admitted && let Some(target) = self.tasks.target_of(&task) {
            self.chains[chain]
                .ctx
                .emitter()
                .emit(target, |section, provenance| {
                    terminal(section, provenance, task.into_owned())
                });
        }
        true
    }

    /// Ends every live task in the arena because the run itself is ending.
    pub(super) fn settle_all_tasks(&mut self, reason: AbandonReason) {
        for owner in self.tasks.live_owners() {
            self.abandon_owned_tasks(owner, reason);
        }
    }
}

#[cfg(test)]
mod tests {
    //! Tests for the task arena and chain-end cleanup.

    use std::num::NonZeroUsize;

    use runvil_engine_types::ids::{ChainId, TaskId};
    use runvil_types::ErrorCode;
    use runvil_vfs::{Origin, VfsRef};

    use super::super::ChainIndex;
    use super::{Stop, TaskArena, TaskBacking, TaskState};
    use crate::error;
    use crate::execute::run::EffectId;
    use crate::test_support::scenario::Scenario;
    use runvil_types::Error;

    fn chain(raw: u32) -> ChainIndex {
        ChainIndex::for_test(raw)
    }

    /// Child task `index` of the root walk.
    fn task(index: u32) -> TaskId {
        TaskId::from(ChainId::root().child(index))
    }

    /// A backing chain at arena index `raw` under a fresh identity.
    fn chain_backing(raw: u32) -> TaskBacking {
        let access = VfsRef::default()
            .acquire(Origin::new("tasks-test"))
            .expect("the default backend acquires");
        TaskBacking::Chain {
            chain: chain(raw),
            exec: access.id(),
        }
    }

    /// Registers child task `index` of the root walk, owned by `owner` and
    /// backed by the chain at arena index `100 + index`.
    fn spawn(arena: &mut TaskArena, owner: ChainIndex, index: u32) -> (TaskId, TaskBacking) {
        let backing = chain_backing(100 + index);
        arena.insert(task(index), backing, owner, format!("worker {index}"), None);
        (task(index), backing)
    }

    /// The task a test chain runs inside.
    fn task_of(owner: ChainIndex) -> std::borrow::Cow<'static, TaskId> {
        let id = match owner.index().checked_sub(100) {
            Some(index) => task(u32::try_from(index).expect("a test index fits u32")),
            None => TaskId::from(ChainId::root()),
        };
        std::borrow::Cow::Owned(id)
    }

    /// Registers child task `index` of the root walk as an internal timer
    /// owned by `owner`.
    fn timer(arena: &mut TaskArena, owner: ChainIndex, index: u32) -> TaskId {
        arena.insert_timer(task(index), EffectId(u64::from(index)), owner);
        task(index)
    }

    #[test]
    fn internal_timers_share_their_target_without_copying_worker_names() {
        let mut arena = TaskArena::default();
        let first = timer(&mut arena, chain(0), 1);
        let second = timer(&mut arena, chain(0), 2);
        let target = arena.target_of(&first).expect("timer registered");
        assert_eq!(target, "timer");
        assert_eq!(arena.entries[&first].target.capacity(), 0);
        assert!(std::ptr::eq(
            target,
            arena.target_of(&second).expect("timer registered")
        ));
        let worker = "worker".repeat(512);
        let buffer = worker.as_ptr().addr();
        arena.insert(task(3), chain_backing(3), chain(0), worker, None);
        let stored = arena.target_of(&task(3)).expect("worker registered");
        assert_eq!(stored.as_ptr().addr(), buffer);
    }

    #[test]
    fn leaf_cleanup_skips_arena_scans_but_nested_owners_still_abandon_tasks() {
        let mut rig = Scenario::sections(&[
            (
                "Main",
                "return tasks.join({ tasks.spawn('../Owner') })[1].result.kind",
            ),
            (
                "Owner",
                "tasks.join({ tasks.spawn('../Leaf') })\n\
                 tasks.spawn('../Leaf')\n\
                 return 'leaked'",
            ),
            ("Leaf", "return 'done'"),
        ])
        .into_rig();
        let (result, _) = rig.done();
        assert_eq!(result.expect("the owner reports its leak"), "tasks_live");
        let arena = &rig.scheduler_for_test().tasks;
        let child = |index| TaskId::from(ChainId::root().child(0).child(index));
        assert_eq!(
            arena.state_of(&child(0)),
            Some(TaskState::Delivered { ok: true })
        );
        assert_eq!(arena.state_of(&child(1)), Some(TaskState::Abandoned));
        assert_eq!(
            arena.cleanup_scans.get(),
            4,
            "only Main and Owner scan for live tasks and execution identities"
        );
    }

    #[test]
    fn abandonment_keeps_timer_cleanup_in_order_without_a_task_path() {
        let mut arena = TaskArena::default();
        let (a, _) = spawn(&mut arena, chain(0), 0);
        let clock = timer(&mut arena, chain(0), 1);
        let (b, _) = spawn(&mut arena, chain(0), 2);
        let other = timer(&mut arena, chain(3), 3);
        arena.idle(&b);
        let stopped = arena.abandon_live(chain(0));
        assert!(matches!(
            stopped.as_slice(),
            [
                super::Abandoned::Task { task: first, idle: false, .. },
                super::Abandoned::Timer(EffectId(1)),
                super::Abandoned::Task { task: last, idle: true, .. }
            ] if *first == a && *last == b
        ));
        assert_eq!(arena.state_of(&clock), Some(TaskState::Abandoned));
        assert_eq!(arena.state_of(&other), Some(TaskState::Running));
        assert!(arena.abandon_live(chain(0)).is_empty());
    }

    #[test]
    fn stopping_a_running_task_ends_it_and_returns_its_backing_and_target() {
        let mut arena = TaskArena::default();
        let (canceled, canceled_backing) = spawn(&mut arena, chain(0), 0);
        let (abandoned, abandoned_backing) = spawn(&mut arena, chain(0), 1);
        assert_eq!(
            arena.stop(&canceled, Stop::Canceled),
            Some(canceled_backing)
        );
        assert_eq!(arena.target_of(&canceled), Some("worker 0"));
        assert_eq!(
            arena.stop(&abandoned, Stop::Abandoned),
            Some(abandoned_backing)
        );
        assert_eq!(arena.target_of(&abandoned), Some("worker 1"));
        assert_eq!(arena.state_of(&canceled), Some(TaskState::Canceled));
        assert_eq!(arena.state_of(&abandoned), Some(TaskState::Abandoned));
    }

    #[test]
    fn stopping_a_task_that_is_not_live_returns_none_and_changes_nothing() {
        let mut arena = TaskArena::default();
        let (done, _) = spawn(&mut arena, chain(0), 0);
        let (canceled, _) = spawn(&mut arena, chain(0), 1);
        assert!(arena.complete(&done, Ok("text".to_owned())).is_some());
        assert!(arena.stop(&canceled, Stop::Canceled).is_some());
        for stop in [Stop::Canceled, Stop::Abandoned] {
            assert_eq!(arena.stop(&done, stop), None);
            assert_eq!(arena.stop(&canceled, stop), None);
            assert_eq!(arena.stop(&task(9), stop), None, "task 9 has no entry");
        }
        assert_eq!(arena.state_of(&done), Some(TaskState::Done { ok: true }));
        assert_eq!(arena.state_of(&canceled), Some(TaskState::Canceled));
        assert_eq!(arena.state_of(&task(9)), None);
    }

    #[test]
    fn a_completed_task_is_done_and_its_outcome_is_taken_once() {
        let mut arena = TaskArena::default();
        let (task, _) = spawn(&mut arena, chain(0), 0);
        let completed = arena
            .complete(&task, Ok("text".to_owned()))
            .expect("a running task completes");
        assert_eq!(completed.owner, chain(0));
        assert_eq!(arena.state_of(&task), Some(TaskState::Done { ok: true }));
        assert_eq!(arena.take_delivery(&task).expect("the outcome"), "text");
        assert_eq!(
            arena.state_of(&task),
            Some(TaskState::Delivered { ok: true })
        );
        assert!(matches!(
            arena.take_delivery(&task),
            Err(error) if error.code == ErrorCode::Internal
        ));
        assert_eq!(
            arena.state_of(&task),
            Some(TaskState::Delivered { ok: true })
        );
    }

    #[test]
    fn a_reply_is_delivered_once_and_its_task_stays_live() {
        let mut arena = TaskArena::default();
        let (task, _) = spawn(&mut arena, chain(0), 0);
        assert_eq!(
            arena
                .first_deliverable(chain(0), std::slice::from_ref(&task))
                .ok(),
            Some(None)
        );
        let owner = arena
            .reply(&task, "draft".to_owned(), None)
            .expect("a running task replies");
        assert_eq!(owner, chain(0));
        assert!(
            arena.owned(chain(0), &task).expect("owned").is_ready(),
            "the reply waits undelivered"
        );
        assert_eq!(
            arena
                .first_deliverable(chain(0), std::slice::from_ref(&task))
                .ok(),
            Some(Some(0))
        );
        assert_eq!(arena.take_delivery(&task).expect("the reply"), "draft");
        assert_eq!(arena.state_of(&task), Some(TaskState::Running));
        assert_eq!(
            arena
                .first_deliverable(chain(0), std::slice::from_ref(&task))
                .ok(),
            Some(None),
            "a running task whose reply was taken has its next result to come"
        );
        assert!(arena.complete(&task, Ok("final".to_owned())).is_some());
        assert_eq!(arena.take_delivery(&task).expect("the final text"), "final");
    }

    #[test]
    fn a_wait_on_an_idle_task_whose_reply_was_taken_is_consumed_until_it_wakes() {
        let mut arena = TaskArena::default();
        let (task, _) = spawn(&mut arena, chain(0), 0);
        assert!(arena.reply(&task, "draft".to_owned(), None).is_some());
        arena.idle(&task);
        assert_eq!(arena.state_of(&task), Some(TaskState::Idle));
        assert!(
            arena.reply(&task, "again".to_owned(), None).is_none(),
            "an idle task cannot reply"
        );
        assert_eq!(arena.take_delivery(&task).expect("the reply"), "draft");
        assert!(matches!(
            arena.first_deliverable(chain(0), std::slice::from_ref(&task)),
            Err(refused) if refused.code == ErrorCode::TaskConsumed
        ));
        assert!(arena.wake(&task), "the owner's message wakes it");
        assert!(!arena.wake(&task), "a running task is not idle");
        assert_eq!(arena.state_of(&task), Some(TaskState::Running));
        assert_eq!(arena.first_deliverable(chain(0), &[task]).ok(), Some(None));
    }

    #[test]
    fn the_idle_cap_probes_only_idle_tasks_and_skips_owner_lookups_until_overflow() {
        let mut arena = TaskArena::default();
        let (first, _) = spawn(&mut arena, chain(0), 0);
        let (second, _) = spawn(&mut arena, chain(0), 1);
        let (third, _) = spawn(&mut arena, chain(0), 2);
        let cap = NonZeroUsize::new(1).expect("the cap is non-zero");
        arena.idle(&first);
        assert_eq!(
            arena.idle_longest_past(cap, &first, |_| panic!("within the cap")),
            None
        );
        arena.idle(&third);
        assert_eq!(
            arena.idle_longest_past(cap, &third, task_of),
            Some(first.clone())
        );
        assert!(arena.wake(&first));
        arena.idle(&second);
        assert_eq!(arena.idle_longest_past(cap, &second, task_of), Some(third));
    }

    #[test]
    fn the_idle_cap_names_the_task_idle_longest_other_than_the_one_replying() {
        let mut arena = TaskArena::default();
        let (first, _) = spawn(&mut arena, chain(0), 0);
        let (second, _) = spawn(&mut arena, chain(0), 1);
        let (third, _) = spawn(&mut arena, chain(0), 2);
        for task in [&second, &first, &third] {
            assert!(arena.reply(task, "reply".to_owned(), None).is_some());
            arena.idle(task);
        }
        let cap = |n| NonZeroUsize::new(n).expect("the cap is non-zero");
        assert_eq!(
            arena.idle_longest_past(cap(3), &third, task_of),
            None,
            "within the cap"
        );
        assert_eq!(
            arena.idle_longest_past(cap(2), &third, task_of),
            Some(second.clone()),
            "the second went idle first"
        );
        assert_eq!(
            arena.idle_longest_past(cap(2), &second, task_of),
            Some(first),
            "the one replying is never the one closed"
        );
    }

    #[test]
    fn the_idle_cap_passes_over_a_task_that_owns_a_live_task_unless_each_one_does() {
        let mut arena = TaskArena::default();
        let (first, _) = spawn(&mut arena, chain(0), 0);
        let (second, _) = spawn(&mut arena, chain(0), 1);
        let (third, _) = spawn(&mut arena, chain(0), 2);
        for task in [&first, &second, &third] {
            assert!(arena.reply(task, "reply".to_owned(), None).is_some());
            arena.idle(task);
        }
        let worker = |index: u32| TaskId::from(ChainId::root().child(index).child(0));
        let cap = NonZeroUsize::new(2).expect("the cap is non-zero");
        arena.insert(
            worker(0),
            chain_backing(200),
            chain(100),
            "w".to_owned(),
            None,
        );
        assert_eq!(
            arena.idle_longest_past(cap, &third, task_of),
            Some(second.clone()),
            "the first owns a live worker"
        );
        arena.insert(
            worker(1),
            chain_backing(201),
            chain(101),
            "w".to_owned(),
            None,
        );
        assert_eq!(
            arena.idle_longest_past(cap, &third, task_of),
            Some(first.clone()),
            "each owns a live worker, so the one idle longest"
        );
        assert!(arena.stop(&worker(0), Stop::Canceled).is_some());
        assert_eq!(
            arena.idle_longest_past(cap, &third, task_of),
            Some(first),
            "an ended worker is not live"
        );
    }

    #[test]
    fn closing_an_idle_task_ends_it_with_its_reply_as_its_result() {
        let mut arena = TaskArena::default();
        let (task, backing) = spawn(&mut arena, chain(0), 0);
        assert_eq!(arena.close(&task), None, "a running task is not idle");
        assert!(arena.reply(&task, "draft".to_owned(), None).is_some());
        arena.idle(&task);
        assert_eq!(arena.close(&task), Some(backing));
        assert_eq!(arena.target_of(&task), Some("worker 0"));
        assert_eq!(arena.state_of(&task), Some(TaskState::Done { ok: true }));
        assert!(
            arena.stop(&task, Stop::Canceled).is_none(),
            "the closed task has ended"
        );
        assert_eq!(arena.take_delivery(&task).expect("the reply"), "draft");
        assert_eq!(
            arena.state_of(&task),
            Some(TaskState::Delivered { ok: true })
        );
        assert!(matches!(
            arena.first_deliverable(chain(0), &[task]),
            Err(refused) if refused.code == ErrorCode::TaskConsumed
        ));
    }

    #[test]
    fn stopping_an_idle_task_drops_its_reply() {
        let mut arena = TaskArena::default();
        let (task, _) = spawn(&mut arena, chain(0), 0);
        assert!(arena.reply(&task, "draft".to_owned(), None).is_some());
        arena.idle(&task);
        assert!(arena.stop(&task, Stop::Canceled).is_some());
        assert_eq!(arena.state_of(&task), Some(TaskState::Canceled));
        assert!(matches!(
            arena.take_delivery(&task),
            Err(error) if error.code == ErrorCode::TaskCanceled
        ));
    }

    #[test]
    fn a_refused_delivery_leaves_the_entry_unchanged() {
        let mut arena = TaskArena::default();
        let (canceled, _) = spawn(&mut arena, chain(0), 0);
        let (abandoned, _) = spawn(&mut arena, chain(0), 1);
        let (running, _) = spawn(&mut arena, chain(0), 2);
        assert!(arena.stop(&canceled, Stop::Canceled).is_some());
        assert!(arena.stop(&abandoned, Stop::Abandoned).is_some());
        for (task, state) in [
            (&canceled, TaskState::Canceled),
            (&abandoned, TaskState::Abandoned),
            (&running, TaskState::Running),
        ] {
            assert!(arena.take_delivery(task).is_err(), "{task}");
            assert_eq!(arena.state_of(task), Some(state), "{task}");
        }
    }

    #[test]
    fn completing_a_task_that_is_not_live_changes_nothing() {
        let mut arena = TaskArena::default();
        let (canceled, _) = spawn(&mut arena, chain(0), 0);
        assert!(arena.stop(&canceled, Stop::Canceled).is_some());
        assert!(arena.complete(&canceled, Ok("late".to_owned())).is_none());
        assert!(arena.complete(&task(9), Ok("unknown".to_owned())).is_none());
        assert_eq!(arena.state_of(&canceled), Some(TaskState::Canceled));
        assert_eq!(arena.state_of(&task(9)), None);
    }

    #[test]
    fn an_ended_or_delivered_task_keeps_its_entry() {
        let mut arena = TaskArena::default();
        let (canceled, _) = spawn(&mut arena, chain(0), 0);
        let (abandoned, _) = spawn(&mut arena, chain(0), 1);
        let (delivered, _) = spawn(&mut arena, chain(0), 2);
        assert!(arena.stop(&canceled, Stop::Canceled).is_some());
        assert!(arena.stop(&abandoned, Stop::Abandoned).is_some());
        assert!(arena.complete(&delivered, Err(Error::canceled())).is_some());
        assert!(arena.take_delivery(&delivered).is_err());
        for task in [&canceled, &abandoned, &delivered] {
            assert_eq!(arena.owner_of(task), Some(chain(0)), "{task}");
        }
        assert_eq!(
            arena.state_of(&delivered),
            Some(TaskState::Delivered { ok: false })
        );
    }

    #[test]
    fn owned_admits_only_the_tasks_owner() {
        let mut arena = TaskArena::default();
        let (task, _) = spawn(&mut arena, chain(1), 0);
        let entry = arena.owned(chain(1), &task).expect("the owner reaches it");
        assert_eq!(entry.target, "worker 0");
        assert!(matches!(
            arena.owned(chain(2), &task),
            Err(refused) if refused == error::make_task_not_owned_error(&task)
        ));
        let unknown = TaskId::from(ChainId::root().child(9));
        assert!(matches!(
            arena.owned(chain(1), &unknown),
            Err(refused) if refused == error::make_task_not_found_error(&unknown)
        ));
    }

    #[test]
    fn visible_also_admits_a_caller_running_inside_the_task() {
        let mut arena = TaskArena::default();
        let (task, _) = spawn(&mut arena, chain(1), 0);
        let outside = TaskId::from(ChainId::root());
        assert!(arena.visible(chain(1), &outside, &task).is_ok());
        assert!(
            arena.visible(chain(7), &task, &task).is_ok(),
            "a call child of the task chain shares its sys.taskid"
        );
        assert!(matches!(
            arena.visible(chain(7), &outside, &task),
            Err(refused) if refused == error::make_task_not_owned_error(&task)
        ));
        let unknown = TaskId::from(ChainId::root().child(9));
        assert!(matches!(
            arena.visible(chain(7), &unknown, &unknown),
            Err(refused) if refused.code == ErrorCode::TaskNotOwned
        ));
    }

    #[test]
    fn owned_and_visible_distinguish_nonexistent_tasks_from_unowned_tasks() {
        let mut arena = TaskArena::default();
        let (task, _) = spawn(&mut arena, chain(1), 0);
        let unknown = TaskId::from(ChainId::root().child(9));
        let unowned = arena.owned(chain(2), &task).unwrap_err();
        let missing = arena.owned(chain(1), &unknown).unwrap_err();
        assert_eq!(unowned.code, ErrorCode::TaskNotOwned);
        assert_eq!(missing.code, ErrorCode::TaskNotOwned);
        assert!(
            unowned.message.contains("is not a task this chain owns"),
            "unowned task message: {}",
            unowned.message
        );
        assert!(
            missing.message.contains("does not exist"),
            "nonexistent task message must distinguish missing from unowned: {}",
            missing.message
        );
        let outside = TaskId::from(ChainId::root());
        let missing_visible = arena.visible(chain(1), &outside, &unknown).unwrap_err();
        assert!(
            missing_visible.message.contains("does not exist"),
            "visible must also distinguish missing from unowned: {}",
            missing_visible.message
        );
    }

    #[test]
    fn live_author_tasks_lists_an_owners_live_tasks_in_spawn_order_without_timers() {
        let mut arena = TaskArena::default();
        let (tenth, _) = spawn(&mut arena, chain(0), 10);
        let (second, _) = spawn(&mut arena, chain(0), 2);
        timer(&mut arena, chain(0), 1);
        let (ended, _) = spawn(&mut arena, chain(0), 3);
        spawn(&mut arena, chain(5), 4);
        let (first, _) = spawn(&mut arena, chain(0), 0);
        assert!(arena.stop(&ended, Stop::Canceled).is_some());
        assert_eq!(arena.live_author_tasks(chain(0)), [first, second, tenth]);
    }
}
