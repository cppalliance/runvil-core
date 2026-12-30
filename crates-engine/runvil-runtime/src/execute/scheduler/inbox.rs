//! The inboxes, the delivery rules, and the arms that read and fill them:
//! `receive`, `send`, `reply`, `arrivals`, and the inbox check before a
//! `chat` round.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, LazyLock};

use runvil_engine_types::event::Event;
use runvil_engine_types::ids::{ChainId, TaskId};
use runvil_lua::{Answer, MessageList, RenderedTools};
use runvil_types::ModelBinding;

use super::admission::ChainTree;
use super::chain::Parked;
use super::tasks::TaskBacking;
use super::{ChainIndex, Scheduler};
use crate::{Result, error};

/// The main chain's task, `0`, which the root walk and its
/// `call` children share.
pub(super) fn main_task() -> &'static TaskId {
    static MAIN: LazyLock<TaskId> = LazyLock::new(|| TaskId::from(ChainId::root()));
    &MAIN
}

/// Every inbox of the run, and the main chain's messages `Run::deliver`
/// queued since the last step.
#[derive(Debug, Default)]
pub(super) struct Inboxes {
    /// Each task's unread messages, oldest first.
    queues: BTreeMap<TaskId, VecDeque<String>>,
    /// The main chain's messages `Run::deliver` queued since the last
    /// step, oldest first, for the next step to apply.
    delivered: Vec<String>,
}

impl Inboxes {
    /// Queues `text` last in `task`'s inbox.
    pub(super) fn push(&mut self, task: &TaskId, text: String) {
        if let Some(queue) = self.queues.get_mut(task) {
            queue.push_back(text);
        } else {
            self.queues.insert(task.clone(), VecDeque::from([text]));
        }
    }

    /// Puts `texts` back first in `task`'s inbox, in order: the messages a
    /// reader took from it and never read.
    pub(super) fn put_back(&mut self, task: &TaskId, texts: Vec<String>) {
        if texts.is_empty() {
            return;
        }
        if let Some(queue) = self.queues.get_mut(task) {
            for text in texts.into_iter().rev() {
                queue.push_front(text);
            }
        } else {
            self.queues.insert(task.clone(), VecDeque::from(texts));
        }
    }

    /// Takes the oldest message in `task`'s inbox.
    pub(super) fn pop(&mut self, task: &TaskId) -> Option<String> {
        self.queues.get_mut(task)?.pop_front()
    }

    /// The messages waiting in `task`'s inbox, oldest first, left in it.
    pub(super) fn queued(&self, task: &TaskId) -> impl Iterator<Item = &str> {
        self.queues
            .get(task)
            .into_iter()
            .flatten()
            .map(String::as_str)
    }

    /// Takes every message in `task`'s inbox, oldest first.
    pub(super) fn take_all(&mut self, task: &TaskId) -> Vec<String> {
        self.queues.remove(task).map(Vec::from).unwrap_or_default()
    }

    /// Drops `task`'s inbox with every message still in it, once the task
    /// stops being live and no chain can read them.
    pub(super) fn discard(&mut self, task: &TaskId) {
        self.queues.remove(task);
    }

    /// A decided run cannot wake a reader. Return any staged messages
    /// after the messages the reader already left behind.
    pub(super) fn keep_undelivered(&mut self) {
        let texts = std::mem::take(&mut self.delivered);
        if texts.is_empty() {
            return;
        }
        let main = main_task();
        if let Some(queue) = self.queues.get_mut(main) {
            queue.extend(texts);
        } else {
            self.queues.insert(main.clone(), VecDeque::from(texts));
        }
    }

    /// Takes the main chain's unread messages, oldest first, for `Done`.
    pub(super) fn take_unread(&mut self) -> Vec<String> {
        self.take_all(main_task())
    }
}

impl Scheduler {
    pub(crate) fn queue_message(&mut self, text: String) -> (Vec<Event>, Option<Event>) {
        if matches!(self.phase, super::Phase::Done) {
            return (Vec::new(), None);
        }
        // Late input must not turn a previously reported result into a
        // second terminal event, even if the last ordinary key was used.
        if matches!(self.phase, super::Phase::Ending(_))
            && (self.ctx.stamps_exhausted() || self.ctx.emitter().next_seq() == u32::MAX)
        {
            self.inboxes.delivered.push(text);
            return (self.ctx.take_events(), None);
        }
        self.deliver_message(text)
    }

    /// Queues `text` for the main chain's inbox, for the next step to
    /// apply, returning buffered events separately from the accepted message.
    pub(crate) fn deliver_message(&mut self, text: String) -> (Vec<Event>, Option<Event>) {
        let events = self.ctx.take_events();
        let Some(provenance) = self.ctx.emitter().stamp_effect() else {
            self.end(Err(error::make_stamp_limit_error()));
            self.inboxes.delivered.push(text);
            return (events, None);
        };
        let section = self
            .chains
            .leaf_of(main_task())
            .map_or_else(
                || self.ctx.prompt().frontmatter().name(),
                |leaf| self.chains[leaf].section_name(),
            )
            .to_owned();
        let message = Event::InboxMessage {
            section,
            provenance,
            text: text.clone(),
        };
        self.inboxes.delivered.push(text);
        (events, Some(message))
    }

    /// Applies the main chain's messages `Run::deliver` queued since the
    /// last step, oldest first, each by the delivery rules.
    pub(super) fn apply_deliveries(&mut self) -> Result<()> {
        if self.inboxes.delivered.is_empty() {
            return Ok(());
        }
        let main = main_task();
        let mut applied = Ok(());
        for text in std::mem::take(&mut self.inboxes.delivered) {
            let delivered = self.deliver_to(main, text);
            applied = applied.and(delivered);
        }
        applied
    }

    /// The first chain of this task waiting for a model round.
    fn inbox_round(&self, task: &TaskId) -> Option<(ChainIndex, super::EffectId)> {
        self.effects
            .awaited_chats()
            .filter(|(id, _)| &self.chains[*id].task == task)
            .min_by_key(|(id, _)| id.index())
    }

    /// Applies one message to `task`'s inbox by the delivery rules.
    fn deliver_to(&mut self, task: &TaskId, text: String) -> Result<()> {
        if let Some(reader) = self.chains.inbox_reader(task) {
            self.chains[reader].end_inbox_wait();
            let answer = if self.tasks.wake(task) {
                Answer::Reply(text)
            } else {
                Answer::Receive(text)
            };
            return self.wake_from_wait(reader, Ok(answer));
        }
        let Some((chain, round)) = self.inbox_round(task) else {
            self.inboxes.push(task, text);
            return Ok(());
        };
        self.abort_effect(round);
        self.chains[chain].anchor.settle(None, None);
        self.answer_inline(chain, Ok(Answer::Arrivals(vec![text])))
    }

    /// Reuse the receive answer so cancellation restores an unread message.
    pub(super) fn dispatch_try_receive(&mut self, id: ChainIndex) -> Result<()> {
        let text = self.inboxes.pop(&self.chains[id].task);
        self.answer_inline(id, Ok(text.map_or(Answer::EmptyInbox, Answer::Receive)))
    }

    /// Dispatches a `receive` request.
    pub(super) fn dispatch_receive(&mut self, id: ChainIndex) -> Result<()> {
        if let Some(text) = self.inboxes.pop(&self.chains[id].task) {
            return self.answer_inline(id, Ok(Answer::Receive(text)));
        }
        self.park_on_inbox(id);
        Ok(())
    }

    /// Dispatches a `reply` request.
    pub(super) fn dispatch_reply(&mut self, id: ChainIndex, text: String) -> Result<()> {
        if &self.chains[id].task == main_task() {
            return self.answer_inline(
                id,
                Err(error::make_lua_runtime_error(
                    "tasks.reply has no owner to reply to on the main chain",
                )),
            );
        }
        let task = &self.chains[id].task;
        let Some(owner) = self.tasks.reply(task, text, self.scope.as_ref()) else {
            return Err(error::make_internal_error(
                "a replying chain's task is running",
            ));
        };
        self.wake_waiter(owner, id)?;
        let task = &self.chains[id].task;
        if let Some(text) = self.inboxes.pop(task) {
            return self.answer_inline(id, Ok(Answer::Reply(text)));
        }
        self.tasks.idle(task);
        self.park_on_inbox(id);
        self.close_past_idle_cap(id);
        Ok(())
    }

    /// Parks the chain on the empty inbox of its task until a message
    /// arrives.
    fn park_on_inbox(&mut self, id: ChainIndex) {
        let chain = &mut self.chains[id];
        chain.parked = Some(Parked::Inbox { waiting: true });
        chain
            .ctx
            .emitter()
            .emit(chain.section_name(), |section, provenance| {
                Event::InboxWaiting {
                    section,
                    provenance,
                }
            });
        let tree = ChainTree {
            chains: &self.chains,
            tasks: &self.tasks,
        };
        self.admission.park(id, &tree, true);
    }

    /// Dispatches a `send` request.
    pub(super) fn dispatch_send(
        &mut self,
        id: ChainIndex,
        task: &TaskId,
        text: String,
    ) -> Result<()> {
        let backing = self
            .tasks
            .owned(id, task)
            .and_then(|entry| match entry.backing {
                TaskBacking::Chain { chain, .. } => Ok(entry.state.is_live().then_some(chain)),
                TaskBacking::Effect(_) => Err(error::make_task_not_owned_error(task)),
            });
        let chain = match backing {
            Ok(Some(chain)) => chain,
            Ok(None) => return self.answer_inline(id, Ok(Answer::Send(false))),
            Err(refused) => return self.answer_inline(id, Err(refused)),
        };
        if self.admission.is_queued(chain) {
            self.inboxes.push(task, text);
            return self.answer_inline(id, Ok(Answer::Send(true)));
        }
        let reader = self.chains.leaf_of(task).unwrap_or(chain);
        self.chains[chain].ctx.emitter().emit(
            self.chains[reader].section_name(),
            |section, provenance| Event::InboxMessage {
                section,
                provenance,
                text: text.clone(),
            },
        );
        self.deliver_to(task, text)?;
        self.answer_inline(id, Ok(Answer::Send(true)))
    }

    /// Dispatches a `chat` request, the loop's next model round over
    /// `list` under `binding`.
    pub(super) fn dispatch_round(
        &mut self,
        id: ChainIndex,
        list: &MessageList,
        binding: Option<ModelBinding>,
        frozen: Option<Arc<RenderedTools>>,
        resolved: bool,
    ) -> Result<()> {
        let arrived = self.inboxes.take_all(&self.chains[id].task);
        if arrived.is_empty() {
            return self.dispatch_chat(id, list, binding, frozen, resolved);
        }
        self.answer_inline(id, Ok(Answer::Arrivals(arrived)))
    }
}

#[cfg(test)]
mod tests {
    use super::{Inboxes, main_task};

    #[test]
    fn late_messages_reuse_the_staged_buffer_for_a_new_inbox() {
        let mut inboxes = Inboxes::default();
        inboxes.keep_undelivered();
        assert!(inboxes.queues.is_empty());

        inboxes.delivered.reserve(17);
        inboxes.delivered.extend(["first".into(), "second".into()]);
        let slots = inboxes.delivered.as_ptr();
        inboxes.keep_undelivered();
        assert!(inboxes.delivered.is_empty());
        assert_eq!(inboxes.queues[main_task()].as_slices().0.as_ptr(), slots);

        inboxes.delivered.push("third".into());
        inboxes.keep_undelivered();
        assert_eq!(inboxes.take_unread(), ["first", "second", "third"]);
        assert!(inboxes.take_unread().is_empty());
    }
}
