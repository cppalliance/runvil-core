import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.Timers
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.admission.Redispatch

/-! Track one deferred chain across asynchronous notifications. A chain
    with a saved request is not simultaneously awaiting a chat. Assume
    ordinary arena indices, callback contracts and an accurate live
    effect table. A payload is opaque here and can carry an identity. -/
namespace Runvil.Suspended.Routing
open Except

variable {A E : Type}

/-- The whole suspended chain, number of ready turns, and all pending
    admission tickets for this chain, in order. -/
def watch (s : State A E) (i : UInt32) :=
  (s.chains.states i, s.ready.count i, s.admission.resuming.filter (fun p => p.1 == i))

private theorem resume_other (h : Hooks A E) (s : State A E) (i j : UInt32)
    (other : i ≠ j) (a : Response A E) (verdict : Except E Unit) (out : State A E)
    (run : resume h s j a = ok (verdict, out)) : watch out i = watch s i := by
  have rev := Ne.symm other
  by_cases blocked : ¬ ∃ r, (s.chains.states j).suspended = some r ∧ r.answer = none
  · obtain ⟨e, failed⟩ := wake_refused h.internal h.queued s.waiting j a
      (fun r active empty => blocked ⟨r, active, empty⟩)
    simp only [resume, failed, bind, Except.bind] at run
    cases run
    rfl
  · obtain ⟨r, active, empty⟩ := Classical.byContradiction blocked
    obtain ⟨next, _, _, _, woke⟩ := wake_exact h.internal h.queued s.waiting j a r active empty
    simp only [resume, woke, bind, Except.bind] at run
    cases run
    cases s.waiting.owners j with
    | none => simp [watch, write, other, rev, State.waiting]
    | some k =>
      by_cases held : k ∈ s.admission.holding <;>
        simp [held, watch, write, other, rev, State.waiting]

/-- Inbox traffic cannot enqueue, replace or deliver an answer to a
    deferred chain. It may still wake a different reader of the same task.
    Exclude a contradictory live chat on the deferred chain itself. -/
theorem message (h : Hooks A E) (s : State A E) (i : UInt32) (p : A)
    (parked : (s.chains.states i).parked = some (.Deferred p))
    (quiet : ∀ k, ¬Round.Live s.view i k)
    (task : Inbox.TaskId) (text : String) (verdict : Except E Unit) (out : State A E)
    (run : route h s task text = ok (verdict, out)) : watch out i = watch s i := by
  cases chosen : reader s.chains.entries task with
  | error e => exact Empty.elim e
  | ok hit =>
    cases hit with
    | some j =>
      obtain ⟨c, mem, _, waiting⟩ := selected_reader task _ _ chosen
      obtain ⟨⟨k, t⟩, _, eq⟩ := List.mem_map.mp mem
      cases eq
      change (s.chains.states j).parked = some (.Inbox true) at waiting
      have other : i ≠ j := by intro e; subst j; rw [parked] at waiting; cases waiting
      have ready : (s.chains.states j).waiting = true := by simp [Chain.waiting, waiting]
      have selected := reader_first h s task text j chosen ready
      by_cases idle : ∃ e stamp, s.tasks.entries task = some e ∧ e.state = .Idle stamp
      · obtain ⟨e, stamp, live, state⟩ := idle
        rw [selected.1 e stamp live state] at run
        simpa [watch, stopped, Arena.put, write, other] using
          resume_other h _ i j other _ _ _ run
      · rw [selected.2 idle] at run
        simpa [watch, stopped, Arena.put, write, other] using
          resume_other h _ i j other _ _ _ run
    | none =>
      have free := (no_reader task _).mp chosen
      obtain ⟨winner, first, valid⟩ := Round.first_live s.view task
      cases winner with
      | none =>
        obtain ⟨_, pushed, _⟩ := fallback h s task text free valid
        rw [pushed] at run
        cases run
        rfl
      | some pair =>
        obtain ⟨j, k⟩ := pair
        have other : i ≠ j := by
          intro eq
          subst j
          exact quiet k valid.1.2
        by_cases active : ∃ r, (s.chains.states j).suspended = some r ∧ r.answer = none
        · obtain ⟨r, running, slot⟩ := active
          obtain ⟨c, _, _, _, done⟩ := chat_delivery h s task text free j k first r running slot
          rw [done] at run
          cases run
          simp [watch, interrupted, Arena.put, write, other, Ne.symm other]
        · obtain ⟨_, rejected⟩ := chat_rejected h s task text free j k first
            (fun r openSlot empty => active ⟨r, openSlot, empty⟩)
          rw [rejected] at run
          cases run
          rfl

end Runvil.Suspended.Routing

namespace Runvil.Deferred
open Suspended Tasks Tasks.Delivery
open DispatchReply (State Payload)
variable {E : Type}

/-- An interval between scheduler turns. The state entering a child
    notification already has the child's new status. The cost counts
    task-path elements copied by timer recovery and child notification,
    excluding message handling and publication of results. -/
inductive Interval (i : UInt32) : State E → State E → Nat → Prop where
  | start (s) : Interval i s s 0
  | message {s m out n} (h : Routing.Hooks (Payload E) E) (task text verdict) :
      Interval i s m n →
      (∀ k, ¬Round.Live m.view i k) →
      Routing.route h m task text = .ok (verdict, out) →
      Interval i s out n
  | child {s m out n} (h : DispatchReply.Hooks E) (tasks : Delivery.Arena E) (child verdict copies) :
      Interval i s m n →
      DispatchReply.metered h { m with tasks } i child = .ok ((verdict, out), copies) →
      Interval i s out (n + copies)
  | timer {s m out n} (h : Timers.Hooks E) (t : TaskId) (entry : Entry E)
      (fired verdict log) :
      Interval i s m n → m.tasks.entries t = some entry → entry.owner = i →
      entry.state.is_live = .ok true →
      Timers.resolve h m t fired [] = .ok ((verdict, out), log) →
      Interval i s out (n + (log.map List.length).sum)

/-- Deferred work retains the same suspended answer slot and payload.
    No extra ready turn or admission ticket is created for it, nor is
    the existing ticket consumed. No timer or child task ID is copied. -/
theorem preserved {i : UInt32} {s out : State E} {n : Nat}
    (history : Interval i s out n) (p : Payload E)
    (parked : (s.chains.states i).parked = some (.Deferred p)) :
    Routing.watch out i = Routing.watch s i ∧ n = 0 := by
  induction history with
  | start => exact ⟨rfl, rfl⟩
  | @message m out n h task text verdict _ quiet run ih =>
    have same : m.chains.states i = s.chains.states i := congrArg Prod.fst ih.1
    have kept := Routing.message h m i p (by rw [same, parked]) quiet task text verdict out run
    exact ⟨kept.trans ih.1, ih.2⟩
  | @child m out n h tasks child verdict copies _ run ih =>
    have same : m.chains.states i = s.chains.states i := congrArg Prod.fst ih.1
    rw [DispatchReply.skip_notify h { m with tasks } child i
      (by simp [DispatchReply.Waits, same, parked])] at run
    cases run
    exact ih
  | @timer m out n h t entry fired verdict log _ found owner live run ih =>
    have same : m.chains.states i = s.chains.states i := congrArg Prod.fst ih.1
    rw [Timers.deferred h m t entry fired found live p (by rw [owner, same, parked])] at run
    change Except.ok ((Except.ok (), Timers.settled m t entry fired), []) = _ at run
    cases run
    exact ih

/-- Project only the fields read by admission. As in Timers, the
    blocked cause and interpretation of opaque payloads are inputs. -/
def board (s : State E) (blocked : UInt32 → Payload E → Status.Blocked)
    (decode : Payload E → Requests.Request A) : Admit.Board (Requests.Request A) :=
  ⟨s.ready, fun i => (s.chains.states i).parked.map fun
    | .Simple b => .Simple (blocked i b)
    | .Deferred x => .Deferred (decode x)
    | .Batch .. => .Batch
    | .Tasks .. => .Tasks
    | .Inbox .. => .Inbox⟩

/-- Once a successful admission pass selects the deferred chain first,
    a continuing ready step with restored capacity presents exactly the
    original request to its handler, even if the handler rejects it. -/
theorem dispatch_next {i : UInt32} {s out : State E} {n : Nat}
    (history : Interval i s out n) (p : Payload E)
    (parked : (s.chains.states i).parked = some (.Deferred p))
    (blocked : UInt32 → Payload E → Status.Blocked) (decode : Payload E → Requests.Request A)
    (empty : out.ready = []) (tail : List Admit.Action)
    (live : ∀ b, Admit.Action.started i b ∉ tail)
    (next : Admission.State) (holder : UInt32)
    (owned : out.owners i = some holder) (held : holder ∈ next.holding)
    (run : Requests.HandlerResult A E) (input : StepChain.Inputs) :
    let r := decode p
    let (ok, after) := Admit.applyPlan (board out blocked decode) (.resumed i :: tail)
    Admit.pending after i = some r ∧
    (ok = true → after.ready = i :: tail.map Admit.Action.id ∧
      Requests.redispatch next out.owners i (Admit.pending after) run input =
        some (fun j => if j = i then none else Admit.pending after j, do
          let pause ← Status.parkedOn r.kind
          let verdict := run (Requests.intended r.kind) r next pause
          Except.ok (.called (Requests.intended r.kind) r next pause,
            ⟨[.takeParked, .dispatch], if verdict.isOk then .next else .error⟩))) := by
  have same : out.chains.states i = s.chains.states i :=
    congrArg Prod.fst (preserved history p parked).1
  exact Admit.resume_head (board out blocked decode) i tail empty (decode p)
    (by simp [board, same, parked]) live next out.owners holder owned held run input

end Runvil.Deferred
