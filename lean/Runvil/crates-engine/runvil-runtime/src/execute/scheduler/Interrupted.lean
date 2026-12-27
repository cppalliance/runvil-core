import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Ready
import Runvil.«crates-engine».«runvil-engine-types».src.cancel.Wake
import Runvil.«crates-engine».«runvil-engine-types».src.emitter.Record

/-! From the sink's explicit interrupt to the next ready-queue check.
    Assume the same run-local flag, visibility of its own release store,
    normal callback returns and successful teardown. This covers a direct
    dispatch on the driver thread. A separate resume can process a Render. -/
namespace Runvil.Interrupted
open Emitter Record Cancel Router Router.Ready Finished

/-- Observe the next cancellation poll following an explicit interrupt.
    Other record outcomes have no such observation. -/
def nextPoll (log : List Record.Action) (handle : CancelHandle) (r : Reads)
    (waiting : Waiters.Registry) : Option (Bool × List Nat) :=
  match log.getLast? with
  | some (.cancel k) =>
    (Wake.observe r waiting false (Wake.cancel k waiting)).bind
      (fun out => handle.isCanceled out.marked [])
  | _ => none

variable (sink : Sink) (task : TaskId) (handle : CancelHandle)
  (r : Reads) (waiting : Waiters.Registry) {p : Provenance} {next : Stamps Record.Event}

theorem poll_limit (linked : sink.interrupt = handle.inner.canceled)
    (limit : sink.stamps.grant task sink.root = (.Limit p, next)) :
    let result := stampEffect ⟨sink, task⟩ []
    result.1 = none ∧
      nextPoll result.2 handle r waiting = some (true, [handle.inner.canceled]) := by
  change (record identityStamp sink task () []).1 = none ∧
    nextPoll (record identityStamp sink task () []).2 handle r waiting = _
  rw [unlock_before_cancel sink task identityStamp () limit]
  refine ⟨rfl, ?_⟩
  simp only [nextPoll, List.getLast?_cons_cons, List.getLast?_singleton, linked]
  exact Wake.local_poll handle r waiting

/-- The next iteration after exhaustion cannot run another ready chain,
    even if inline error recovery put it back on the queue. The ending
    reports the stamp error (706), overriding cancellation. -/
theorem stop_before_chain {A I S L F : Type} (q : Queue A I S L F)
    (s settled torn : Machine A I S L F) (after : Bool)
    (linked : sink.interrupt = handle.inner.canceled)
    (limit : sink.stamps.grant task sink.root = (.Limit p, next))
    (running : s.phase = .Running)
    (tasks : q.life.terminateTasks s = .ok settled)
    (cleanup : q.life.teardown settled = .ok torn)
    (closed : q.life.exhausted (q.life.report torn.rest false) = true) :
    let poll := nextPoll (stampEffect ⟨sink, task⟩ []).2 handle r waiting
    poll.map (fun observed => tick q observed.1 after s) =
      some (.ok (.stop { torn with
        rest := q.life.report torn.rest false
        phase := .Ending (.error { q.life.failure with code := 706 }) })) := by
  dsimp only
  rw [(poll_limit sink task handle r waiting linked limit).2, Option.map_some]
  rw [cancel_before_work, after_report q.life s settled torn (.error q.canceled) running tasks cleanup]
  simp only [Except.isOk, Except.toBool, closed]
  rfl

end Runvil.Interrupted
