//! Tests for a tool call's desk: a request joins its desk at its future's
//! first poll and announces its call, an outcome wakes and resolves the
//! oldest request the loop took, a dropped future's request is never
//! reported or has its outcome discarded, and the run's queue wakes the
//! loop.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Wake;

use runvil_engine::{Prompt, Run, RunParams, RunSeed, Step};
use runvil_types::Timestamp;

use super::*;

/// Counts the times it is woken.
#[derive(Default)]
struct Woken(AtomicUsize);

impl Wake for Woken {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

impl Woken {
    fn count(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

/// A waker that counts on `woken`.
fn waker_of(woken: &Arc<Woken>) -> Waker {
    Waker::from(Arc::clone(woken))
}

/// Effect ids for opening a desk and binding requests. Only a run makes
/// `EffectId`s, so this reads the ids of a small run's effects.
fn effect_ids() -> (EffectId, EffectId) {
    let source = "---\nname: t\ndescription: d\nrunvil: 0\n---\n\n\
        ## Only\n\n```lua\nstore.exists('a')\nreturn store.exists('b')\n```\n";
    let prompt = Prompt::parse(&|_: &str| Ok(source.to_owned()), "prompt")
        .expect("the fixture prompt parses");
    let params = RunParams::new(RunSeed::from_bytes([7; 32]), Timestamp::UNIX_EPOCH);
    let mut run = Run::new(Arc::new(prompt), "{}", params);
    let Step::Pending { effects, .. } = run.step() else {
        panic!("the fixture run issues an effect");
    };
    let first = effects[0].id;
    run.resume(
        first,
        runvil_engine::effect::EffectAnswer::Vfs(Ok(VfsOutcome::Bool(false))),
    );
    let Step::Pending { effects, .. } = run.step() else {
        panic!("the fixture run issues a second effect");
    };
    (first, effects[0].id)
}

fn call_id() -> EffectId {
    effect_ids().0
}

/// A write of `text` to `path`.
fn write(path: &str, text: &str) -> VfsOp {
    VfsOp::Write {
        path: path.to_owned(),
        contents: text.as_bytes().to_vec(),
    }
}

/// Polls `request` once with a waker that counts on `woken`.
fn poll(
    request: &mut BoxFuture<'_, Result<VfsOutcome, VfsError>>,
    woken: &Arc<Woken>,
) -> Poll<Result<VfsOutcome, VfsError>> {
    request
        .as_mut()
        .poll(&mut Context::from_waker(&waker_of(woken)))
}

/// Whether the run's queue holds a call now.
fn announced(asked: &Asked) -> Option<EffectId> {
    match asked.poll_next(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(call) => Some(call),
        Poll::Pending => None,
    }
}

#[test]
fn a_request_joins_its_desk_at_its_first_poll_and_resolves_with_the_outcome_the_loop_delivers() {
    let asked = Arc::new(Asked::default());
    let (call, file_id) = effect_ids();
    let desk = CallDesk::open(call, &asked);
    let woken = Arc::new(Woken::default());

    let mut request = desk.request(write("/a.md", "a"));
    assert!(
        desk.next_request().is_none(),
        "an unpolled request is not at the desk"
    );
    assert_eq!(announced(&asked), None);

    assert!(poll(&mut request, &woken).is_pending());
    assert_eq!(announced(&asked), Some(call), "the call is announced once");
    assert_eq!(announced(&asked), None);
    let (ticket, op) = desk.next_request().expect("queued request");
    assert_eq!(op, write("/a.md", "a"));
    desk.bind(file_id, ticket);
    assert!(desk.next_request().is_none());
    assert!(poll(&mut request, &woken).is_pending(), "no outcome yet");
    assert_eq!(woken.count(), 0);

    desk.deliver(file_id, Ok(VfsOutcome::Unit));
    assert_eq!(woken.count(), 1, "the outcome wakes the request's future");
    assert_eq!(
        poll(&mut request, &woken),
        Poll::Ready(Ok(VfsOutcome::Unit))
    );
    assert!(
        matches!(
            poll(&mut request, &woken),
            Poll::Ready(Err(VfsError::Backend { .. }))
        ),
        "a resolved request has no second outcome"
    );
}

#[test]
fn the_requests_of_one_call_resolve_by_their_bound_effect_id() {
    let asked = Arc::new(Asked::default());
    let (call, second_id) = effect_ids();
    let first_id = call;
    let desk = CallDesk::open(call, &asked);
    let woken = Arc::new(Woken::default());
    let mut first = desk.request(write("/first.md", "1"));
    let mut second = desk.request(write("/second.md", "2"));
    // The second future is polled first, so its request is the older.
    assert!(poll(&mut second, &woken).is_pending());
    assert!(poll(&mut first, &woken).is_pending());
    assert_eq!(announced(&asked), Some(call));
    assert_eq!(announced(&asked), Some(call), "one entry for each request");

    let (t2, op2) = desk.next_request().expect("older request");
    assert_eq!(op2, write("/second.md", "2"));
    desk.bind(second_id, t2);
    let (t1, op1) = desk.next_request().expect("newer request");
    assert_eq!(op1, write("/first.md", "1"));
    desk.bind(first_id, t1);
    let missing = VfsError::NotFound {
        path: "/second.md".to_owned(),
    };
    desk.deliver(first_id, Ok(VfsOutcome::Bool(true)));
    assert!(
        poll(&mut second, &woken).is_pending(),
        "its outcome is bound separately"
    );
    assert_eq!(
        poll(&mut first, &woken),
        Poll::Ready(Ok(VfsOutcome::Bool(true)))
    );
    desk.deliver(second_id, Err(missing.clone()));
    assert_eq!(poll(&mut second, &woken), Poll::Ready(Err(missing)));
}

#[test]
fn a_request_whose_future_is_dropped_before_the_loop_takes_it_is_never_reported() {
    let asked = Arc::new(Asked::default());
    let (call, kept_id) = effect_ids();
    let desk = CallDesk::open(call, &asked);
    let woken = Arc::new(Woken::default());
    let mut dropped = desk.request(write("/dropped.md", "x"));
    let mut kept = desk.request(write("/kept.md", "y"));
    assert!(poll(&mut dropped, &woken).is_pending());
    assert!(poll(&mut kept, &woken).is_pending());
    // lint-allow(drop-call-result): test drops the pending request future to verify queue removal
    drop(dropped);

    // The run's queue still holds the dropped request's entry, and the
    // desk hands the loop the request that is left.
    assert_eq!(announced(&asked), Some(call));
    let (kept_ticket, kept_op) = desk.next_request().expect("kept request");
    assert_eq!(kept_op, write("/kept.md", "y"));
    desk.bind(kept_id, kept_ticket);
    assert_eq!(announced(&asked), Some(call));
    assert!(desk.next_request().is_none(), "the dropped request is gone");
    desk.deliver(kept_id, Ok(VfsOutcome::Unit));
    assert_eq!(poll(&mut kept, &woken), Poll::Ready(Ok(VfsOutcome::Unit)));
}

#[test]
fn the_outcome_of_a_request_whose_future_is_dropped_after_the_loop_took_it_is_discarded() {
    let asked = Arc::new(Asked::default());
    let (dropped_id, kept_id) = effect_ids();
    let desk = CallDesk::open(dropped_id, &asked);
    let woken = Arc::new(Woken::default());
    let mut dropped = desk.request(write("/dropped.md", "x"));
    let mut kept = desk.request(write("/kept.md", "y"));
    assert!(poll(&mut dropped, &woken).is_pending());
    assert!(poll(&mut kept, &woken).is_pending());
    let (td, opd) = desk.next_request().expect("dropped request");
    assert_eq!(opd, write("/dropped.md", "x"));
    desk.bind(dropped_id, td);
    let (tk, opk) = desk.next_request().expect("kept request");
    assert_eq!(opk, write("/kept.md", "y"));
    desk.bind(kept_id, tk);
    // lint-allow(drop-call-result): test drops the in-flight request future to verify outcome discard
    drop(dropped);

    // The operation still happened. Its outcome reaches no one, and the
    // other request resolves by its own id.
    desk.deliver(dropped_id, Ok(VfsOutcome::Bool(false)));
    assert_eq!(woken.count(), 0, "no future waits on the first outcome");
    assert!(poll(&mut kept, &woken).is_pending());
    desk.deliver(kept_id, Ok(VfsOutcome::Unit));
    assert_eq!(woken.count(), 1);
    assert_eq!(poll(&mut kept, &woken), Poll::Ready(Ok(VfsOutcome::Unit)));
    desk.deliver(kept_id, Ok(VfsOutcome::Unit));
    assert_eq!(
        woken.count(),
        1,
        "an outcome no request is owed wakes no one"
    );
}

#[test]
fn a_request_wakes_a_loop_that_waits_on_the_empty_queue() {
    let asked = Arc::new(Asked::default());
    let call = call_id();
    let desk = CallDesk::open(call, &asked);
    let loop_woken = Arc::new(Woken::default());
    assert!(
        asked
            .poll_next(&mut Context::from_waker(&waker_of(&loop_woken)))
            .is_pending()
    );

    let mut request = desk.request(write("/a.md", "a"));
    assert_eq!(loop_woken.count(), 0, "an unpolled request wakes no one");
    assert!(poll(&mut request, &Arc::new(Woken::default())).is_pending());
    assert_eq!(loop_woken.count(), 1);
    assert_eq!(announced(&asked), Some(call));
}

#[test]
fn a_request_put_back_and_taken_again_counts_once_toward_the_executors_turn() {
    let asked = Asked::default();
    let early = (1..REQUESTS_PER_TURN).filter(|_| asked.turn_due()).count();
    asked.put_back(call_id(), false);
    let again = asked.turn_due();
    let turned = asked.turn_due();
    asked.put_back(call_id(), turned);
    let retaken = asked.turn_due();
    let after = (1..REQUESTS_PER_TURN).filter(|_| asked.turn_due()).count();

    assert_eq!(
        (early, again, turned, retaken, after),
        (0, false, true, true, 0)
    );
}
