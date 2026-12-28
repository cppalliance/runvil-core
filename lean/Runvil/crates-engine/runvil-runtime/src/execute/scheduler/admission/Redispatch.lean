import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Requests
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.admission.Admit

/-! Admission can clear a queued marker, but it must leave actual work
    parked until that chain's step. Assume valid slots, the same live
    holder, and a plan that does not also start this chain as a new one.
    The ready step is conditional on the drain continuing uncanceled. -/
namespace Runvil.Admit
open Requests

def pending (board : Board (Request A)) (id : UInt32) : Option (Request A) :=
  match board.parked id with
  | some (.Deferred r) => some r
  | _ => none

/-- No action in the admission pass can lose a deferred request,
    even if a later start fails. On success the first resumed ID is
    the next to run. Its handler consumes the original payload, leaving
    every other deferred slot intact up to handler entry. -/
theorem resume_head (before : Board (Request A)) (id : UInt32) (tail : List Action)
    (empty : before.ready = []) (r : Request A) (parked : before.parked id = some (.Deferred r))
    (live : ∀ b, Action.started id b ∉ tail)
    (next : Admission.State) (owners : Admission.Owners) (holder : UInt32)
    (owned : owners id = some holder) (held : holder ∈ next.holding)
    (run : HandlerResult A E) (input : StepChain.Inputs) :
    let plan := Action.resumed id :: tail
    let (ok, after) := applyPlan before plan
    pending after id = some r ∧
    (ok = true → after.ready = id :: tail.map Action.id ∧
      redispatch next owners id (pending after) run input =
        some (fun j => if j = id then none else pending after j, do
          let pause ← Status.parkedOn r.kind
          let verdict := run (intended r.kind) r next pause
          Except.ok (.called (intended r.kind) r next pause,
            ⟨[.takeParked, .dispatch], if verdict.isOk then .next else .error⟩))) := by
  intro plan
  generalize h : applyPlan before plan = p
  obtain ⟨ok, after⟩ := p
  have same := Admit.deferred before plan id r parked (by simp [plan, live])
  rw [h] at same
  have saved : pending after id = some r := by simp [pending, show after.parked id = _ from same]
  refine ⟨saved, ?_⟩
  intro good
  have ready := success before plan (by rw [h]; exact good)
  rw [h, empty] at ready
  refine ⟨ready, ?_⟩
  simp only [redispatch, StepChain.takeDeferred, saved, Option.map_some,
    retry_admitted r next owners id run input holder owned held]

end Runvil.Admit
