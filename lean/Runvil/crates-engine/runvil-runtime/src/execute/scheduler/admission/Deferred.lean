import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.admission.ResumeDelay
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.admission.Focus
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.Timers
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.admission.Redispatch

/-! Track a deferred request or a parent awaiting a synchronous return
    across notifications. Exclude a simultaneous live chat on that chain. Assume
    ordinary arena indices, callback contracts and an accurate live
    effect table. A payload is opaque here and can carry an identity. -/
namespace Runvil.Suspended.Routing
open Except

variable {A E : Type}

/-- The whole suspended chain, number of ready turns, pending resumption
    tickets for this chain and the spawn queue, in order. -/
def watch (s : State A E) (i : UInt32) :=
  (s.chains.states i, s.ready.count i, s.admission.resuming.filter (fun p => p.1 == i),
    s.admission.spawned)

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

/-- A chain that is neither waiting for inbox input nor handling a
    live chat cannot be woken by inbox traffic, even when another chain
    reads the same task's inbox. -/
theorem message (h : Hooks A E) (s : State A E) (i : UInt32)
    (parked : (s.chains.states i).parked ≠ some (.Inbox true))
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
      have other : i ≠ j := by intro e; subst j; exact parked waiting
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
inductive Notifications (i : UInt32) (allowed : Timers.Hooks E → Prop) : State E → State E → Nat → Prop where
  | start (s) : Notifications i allowed s s 0
  | message {s m out n} (h : Routing.Hooks (Payload E) E) (task text verdict) :
      Notifications i allowed s m n →
      (∀ k, ¬Round.Live m.view i k) →
      Routing.route h m task text = .ok (verdict, out) →
      Notifications i allowed s out n
  | child {s m out n} (h : DispatchReply.Hooks E) (tasks : Delivery.Arena E) (child verdict copies) :
      Notifications i allowed s m n →
      DispatchReply.metered h { m with tasks } i child = .ok ((verdict, out), copies) →
      Notifications i allowed s out (n + copies)
  | timer {s m out n} (h : Timers.Hooks E) (t : TaskId) (entry : Entry E)
      (fired verdict log) :
      Notifications i allowed s m n → m.tasks.entries t = some entry → entry.owner = i →
      entry.state.is_live = .ok true → allowed h →
      Timers.resolve h m t fired [] = .ok ((verdict, out), log) →
      Notifications i allowed s out (n + (log.map List.length).sum)

abbrev Interval (i : UInt32) (s out : State E) := Notifications i (fun _ => True) s out

private theorem unchanged {i : UInt32} {s out : State E} {n : Nat}
    {allowed : Timers.Hooks E → Prop} (history : Notifications i allowed s out n) (p : Payload E)
    (parked : (s.chains.states i).parked = some (.Deferred p) ∨
      ((s.chains.states i).parked = some (.Simple p) ∧ ∀ h, allowed h → h.blocked i p = .Call)) :
    Routing.watch out i = Routing.watch s i ∧ n = 0 := by
  induction history with
  | start => exact ⟨rfl, rfl⟩
  | @message m out n h task text verdict _ quiet run ih =>
    have same : m.chains.states i = s.chains.states i := congrArg Prod.fst ih.1
    have kept := Routing.message h m i (by
      rcases parked with saved | ⟨saved, _⟩ <;> simp [same, saved]) quiet task text verdict out run
    exact ⟨kept.trans ih.1, ih.2⟩
  | @child m out n h tasks child verdict copies _ run ih =>
    have same : m.chains.states i = s.chains.states i := congrArg Prod.fst ih.1
    rw [DispatchReply.skip_notify h { m with tasks } child i
      (by rcases parked with saved | ⟨saved, _⟩ <;> simp [DispatchReply.Waits, same, saved])] at run
    cases run
    exact ih
  | @timer m out n h t entry fired verdict log _ found owner live permitted run ih =>
    have same : m.chains.states i = s.chains.states i := congrArg Prod.fst ih.1
    rw [Timers.protected_wait h m t entry fired found live p (by
      rw [owner, same]
      rcases parked with saved | ⟨saved, valid⟩
      · exact .inl saved
      · exact .inr ⟨saved, valid h permitted⟩)] at run
    change Except.ok ((Except.ok (), Timers.settled m t entry fired), []) = _ at run
    cases run
    exact ih

/-- Deferred work retains the same suspended answer slot and payload.
    No extra ready turn or admission ticket is created for it, nor is
    the existing ticket consumed. No timer or child task ID is copied. -/
theorem preserved {i : UInt32} {s out : State E} {n : Nat}
    (history : Interval i s out n) (p : Payload E)
    (parked : (s.chains.states i).parked = some (.Deferred p)) :
    Routing.watch out i = Routing.watch s i ∧ n = 0 := by
  exact unchanged history p (.inl parked)

/-- Neither another child's completion, a timer nor inbox traffic can
    supply the synchronous return. The parent cannot gain a turn or a
    resumption ticket and its answer slot is unchanged. -/
theorem parent {i : UInt32} {s out : State E} {n : Nat} (p : Payload E)
    (history : Notifications i (fun h => h.blocked i p = .Call) s out n)
    (parked : (s.chains.states i).parked = some (.Simple p)) :
    Routing.watch out i = Routing.watch s i ∧ n = 0 := by
  exact unchanged history p (.inr ⟨parked, fun _ h => h⟩)

/-- Once a synchronous child returns, its parent's previously empty
    answer slot holds the exact value or error. The turn is unique,
    even after the modeled inbox, child and timer notifications. Status
    reports "call" while waiting and clears as soon as the answer arrives.
    Delivering a second answer before that turn cannot enqueue it again. -/
theorem return_once {i child : UInt32} {s out : State E} {n : Nat}
    {a : Admission.Arena} {live : Admission.Focus.Current}
    (order : Admission.Earlier a) (trace : Admission.Focus.History a live)
    (running : live child) (childOf : a.kind child = .Call i)
    (p : Payload E) (history : Notifications i (fun h => h.blocked i p = .Call) s out n)
    (parked : (s.chains.states i).parked = some (.Simple p))
    (r : Running (Payload E) E) (waiting : (s.chains.states i).suspended = some r)
    (empty : r.answer = none) (absent : i ∉ s.ready)
    (decode : Payload E → Status.Blocked) (cause : decode p = .Call)
    (internal : String → E) (result : Except E (Payload E)) :
    let response := result.map Answer.Call
    n = 0 ∧ i ∉ out.ready ∧ Admission.Release.recipient a child = some i ∧
    Admission.Focus.History a (Admission.Focus.handoff live child i) ∧
    Status.showTag (Status.observe decode (out.chains.states i)) = .ok (some "call") ∧
    ∃ after, Routing.inlineAnswer internal out i response = .ok (.ok (), after) ∧
      after.ready = out.ready ++ [i] ∧ after.ready.count i = 1 ∧
      (after.chains.states i).suspended = some {r with answer := some response} ∧
      Status.showTag (Status.observe decode (after.chains.states i)) = .ok none ∧
      ∀ again, ∃ msg, Routing.inlineAnswer internal after i again =
        .ok (.error (internal msg), after) := by
  intro response
  obtain ⟨kept, cost⟩ := parent p history parked
  have same : out.chains.states i = s.chains.states i := congrArg Prod.fst kept
  have count : out.ready.count i = s.ready.count i := congrArg Prod.fst (congrArg Prod.snd kept)
  have zero : out.ready.count i = 0 := count.trans (List.count_eq_zero_of_not_mem absent)
  have before : Status.showTag (Status.observe decode (out.chains.states i)) = .ok (some "call") := by
    obtain ⟨e, entered, active⟩ := Option.bind_eq_some_iff.mp waiting
    rw [same, Status.observe, entered, parked]
    simp only [Option.map, cause]
    exact Status.status_at_dispatch .Call e r active empty
  obtain ⟨sent, next, _, _, c, saved, marker, delivered⟩ :=
    Admission.Focus.back order trace running childOf internal out r (by rw [same, waiting]) empty result
  let after := {out with chains := out.chains.put i c, ready := out.ready ++ [i]}
  have answered : (after.chains.states i).suspended = some {r with answer := some response} := by
    simp [after, Routing.Arena.put, Suspended.write, saved, response]
  refine ⟨cost, List.count_eq_zero.mp zero, sent, next, before, after, delivered, rfl,
    by simp [after, zero], answered, ?_, fun again => ?_⟩
  · rw [Status.answered decode _ _ answered (by simp)]
    simp [after, Routing.Arena.put, Suspended.write, marker, same, parked, cause]
  apply Children.inline_rejected internal after i again
  intro old eq
  rw [answered] at eq
  cases eq
  simp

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

/-- An admission pass cannot resume a parent that handed off the
    turn to its child. Even a partial pass that fails when starting an
    unrelated task leaves the parent's wait intact. -/
theorem parent_plan {i : UInt32} {s out : State E} {n : Nat} (p : Payload E)
    (history : Notifications i (fun h => h.blocked i p = .Call) s out n)
    (parked : (s.chains.states i).parked = some (.Simple p))
    (absent : i ∉ s.ready) (unqueued : i ∉ s.admission.resuming.map Prod.fst)
    (notSpawn : i ∉ s.admission.spawned.map Prod.fst)
    (blocked : UInt32 → Payload E → Status.Blocked) (cause : blocked i p = .Call)
    (decode : Payload E → Requests.Request A)
    (tree : Admission.Tree) (existsAt : Nat → Bool) :
    let plan := (out.admission.planned tree).map (Admission.ResumeDelay.action existsAt)
    let after := (Admit.applyPlan (board out blocked decode) plan).2
    i ∉ after.ready ∧ after.parked i = some (.Simple .Call) := by
  intro plan after
  have kept := (parent p history parked).1
  have same : out.chains.states i = s.chains.states i := congrArg Prod.fst kept
  have count : out.ready.count i = s.ready.count i := congrArg Prod.fst (congrArg Prod.snd kept)
  have tickets := congrArg Prod.snd (congrArg Prod.snd kept)
  have missing : i ∉ out.admission.resuming.map Prod.fst := by
    intro hit
    obtain ⟨r, mem, eq⟩ := List.mem_map.mp hit
    have found : r ∈ out.admission.resuming.filter (fun x => x.1 == i) :=
      List.mem_filter.mpr ⟨mem, by simp [eq]⟩
    rw [show out.admission.resuming.filter _ = _ from congrArg Prod.fst tickets] at found
    exact unqueued (List.mem_map.mpr ⟨r, (List.mem_filter.mp found).1, eq⟩)
  have spawns : out.admission.spawned = s.admission.spawned := congrArg Prod.snd tickets
  have skip : i ∉ plan.map Admit.Action.id := by
    intro seen
    obtain ⟨act, hit, rfl⟩ := List.mem_map.mp seen
    obtain ⟨c, chosen, rfl⟩ := List.mem_map.mp hit
    obtain ⟨j, encoded, queued⟩ := Admission.planned_queued _ _ _ chosen
    have key : (Admission.ResumeDelay.action existsAt c).id = j := by
      have id : (Admission.ResumeDelay.action existsAt c).id = UInt32.ofNat c.chain := by
        cases c <;> rfl
      rw [id, encoded]
      simp
    rw [← key] at queued
    rw [spawns] at queued
    exact queued.elim missing notSpawn
  apply Admit.untouched _ plan i skip
  · exact List.count_eq_zero.mp (count.trans (List.count_eq_zero_of_not_mem absent))
  · simp [board, same, parked, cause]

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
