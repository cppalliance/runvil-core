//! A single writer orders capture commands, interim ticks and completions.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{self, Instant, MissedTickBehavior};

use super::result_mailbox::ItemResult;
use super::session::MAX_COMMITTED_ITEMS_PER_SESSION;
use super::{Error, Event, GenerationLease, Hypothesis, Session, SessionError, TakeId};

type Reply<T> = oneshot::Sender<Result<T, Error>>;

#[derive(Debug)]
pub(super) enum Command {
    Append(Vec<i16>, Reply<TakeId>),
    Commit(Reply<TakeId>),
    Clear(Reply<()>),
}

// One pass may deliver a cleanup failure, an interim, a landed final
// update and all committed items. Leave room for a commit between passes.
const PASS_EVENTS: usize = 3 + MAX_COMMITTED_ITEMS_PER_SESSION;
const EVENT_CAPACITY: usize = 32;
type Queue = Arc<Mutex<VecDeque<Result<Event, Error>>>>;

#[derive(Debug)]
pub(super) struct Events {
    queue: Queue,
    ready: mpsc::Receiver<()>,
}

pub(super) struct Outbox {
    queue: Queue,
    wake: mpsc::Sender<()>,
}

pub(super) fn events() -> (Outbox, Events) {
    let queue = Arc::new(Mutex::new(VecDeque::with_capacity(EVENT_CAPACITY)));
    let (wake, ready) = mpsc::channel(1);
    (
        Outbox {
            queue: queue.clone(),
            wake,
        },
        Events { queue, ready },
    )
}

impl Events {
    pub(super) async fn recv(&mut self) -> Result<Event, Error> {
        loop {
            if let Some(event) = self
                .queue
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pop_front()
            {
                return event;
            }
            self.ready.recv().await.ok_or(Error::Closed)?;
        }
    }
}

impl Outbox {
    fn room(&self) -> usize {
        EVENT_CAPACITY.saturating_sub(
            self.queue
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .len(),
        )
    }

    fn push(&self, event: Result<Event, Error>) {
        let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        debug_assert!(queue.len() < EVENT_CAPACITY);
        queue.push_back(event);
        drop(queue);
        // Wakeups coalesce. A full wake channel means recv is already ready.
        let _ = self.wake.try_send(());
    }

    fn update(&self, result: Result<Option<Hypothesis>, SessionError>) {
        match result {
            Ok(Some(update)) => self.push(Ok(Event::Hypothesis(update))),
            Ok(None) => (),
            Err(error) => self.push(Err(error.into())),
        }
    }

    fn discard(&self, id: &str) {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner).retain(
            |result| !matches!(result, Ok(Event::Hypothesis(update)) if update.take.as_str() == id),
        );
    }
}

fn full() -> Error {
    Error::Capacity("consume pending speech events before submitting more audio".into())
}

async fn handle(session: &mut Session, outbox: &Outbox, command: Command) {
    match command {
        Command::Append(samples, reply) => {
            let accepted = if outbox.room() <= PASS_EVENTS {
                Err(full())
            } else {
                session
                    .append(&samples)
                    .and_then(|()| {
                        session
                            .input()
                            .map(|input| TakeId(input.item_id().to_owned()))
                            .ok_or(SessionError::NoInput)
                    })
                    .map_err(Error::from)
            };
            let _ = reply.send(accepted);
        }
        Command::Clear(reply) => {
            let id = session.input().map(|input| input.item_id().to_owned());
            let result = session.clear();
            if result.is_ok()
                && let Some(id) = id
            {
                outbox.discard(&id);
            }
            let _ = reply.send(result.map_err(Error::from));
        }
        Command::Commit(reply) => {
            if session.interim_finished() {
                if outbox.room() == 0 {
                    let _ = reply.send(Err(full()));
                    return;
                }
                // Accept a finished interim before sealing: its evidence can
                // settle a short word the final pass would otherwise skip.
                outbox.update(session.finish_interim().await);
            }
            let result = session
                .commit()
                .map(|receipt| TakeId(receipt.item_id().to_owned()));
            let _ = reply.send(result.map_err(Error::from));
        }
    }
}

async fn complete(session: &mut Session, outbox: &Outbox) -> Result<(), SessionError> {
    if let Err(error) = session.reap_canceled().await {
        outbox.push(Err(error.into()));
    }
    if session.interim_finished() {
        outbox.update(session.finish_interim().await);
        session.catch_up_interim()?;
    }
    outbox.update(session.finalized_update());
    for result in session.finish_ready().await {
        let event = match result {
            ItemResult::Completed {
                item_id,
                transcript,
                seconds,
            } => Event::Completed {
                take: TakeId(item_id),
                transcript,
                seconds,
            },
            ItemResult::Failed { item_id, failure } => Event::Failed {
                take: TakeId(item_id),
                message: failure.diagnostic().to_owned(),
            },
        };
        outbox.push(Ok(event));
    }
    Ok(())
}

pub(super) async fn run(
    mut session: Session,
    lease: GenerationLease,
    mut commands: mpsc::Receiver<Command>,
    outbox: Outbox,
) {
    let mut completions = time::interval(Duration::from_millis(10));
    completions.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut interims = time::interval_at(Instant::now() + lease.interval(), lease.interval());
    interims.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        // The consumer may be waiting for an append or commit reply. Never
        // wait on event delivery here: pause polling at the high-water mark.
        let result = tokio::select! {
            biased;
            () = lease.cancelled() => break,
            _ = completions.tick() => {
                if outbox.room() <= PASS_EVENTS { continue }
                complete(&mut session, &outbox).await
            }
            _ = interims.tick() => {
                if outbox.room() <= PASS_EVENTS { continue }
                session.schedule_interim()
            }
            command = commands.recv() => {
                let Some(command) = command else { break };
                handle(&mut session, &outbox, command).await;
                continue;
            }
        };
        if let Err(error) = result {
            outbox.push(Err(error.into()));
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{complete, events};
    use crate::realtime::registry::SessionRegistry;
    use crate::realtime::{Event, Session};

    #[tokio::test]
    async fn complete_delivers_other_takes_when_one_finalization_panics() {
        let registration = SessionRegistry::default()
            .register()
            .expect("session registers");
        let mut session = Session::new(registration, None);

        session.append(&[0; 2_400]).expect("first audio appends");
        let failed_id = session
            .commit()
            .expect("first item commits")
            .item_id()
            .to_owned();
        session.append(&[0; 2_400]).expect("second audio appends");
        let ok_id = session
            .commit()
            .expect("second item commits")
            .item_id()
            .to_owned();

        session
            .replace_finalization(&failed_id, async {
                panic!("simulated driver finalization panic");
            })
            .expect("panicking task attaches");
        session
            .replace_finalization(&ok_id, async { Ok("healthy take".to_owned()) })
            .expect("healthy task attaches");

        let (outbox, mut rx) = events();
        let mut delivered = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while delivered.len() < 2 {
                complete(&mut session, &outbox)
                    .await
                    .expect("per-item finalization failure must not abort the driver");
                while outbox.room() < super::EVENT_CAPACITY {
                    delivered.push(rx.recv().await.expect("event is not a fatal driver error"));
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("driver delivers both terminal events");

        assert!(delivered.iter().any(|event| matches!(
            event,
            Event::Failed { take, message } if take.as_str() == failed_id && !message.is_empty()
        )));
        assert!(delivered.iter().any(|event| matches!(
            event,
            Event::Completed { take, transcript, .. }
                if take.as_str() == ok_id && transcript == "healthy take"
        )));
    }
}
