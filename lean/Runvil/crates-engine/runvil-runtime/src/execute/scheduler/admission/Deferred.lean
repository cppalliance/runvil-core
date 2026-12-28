import Runvil.«crates-engine».«runvil-runtime».src.execute.run.ReceiptReply
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Resume
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.admission.ResumeDelay
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.admission.Focus
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.Timers
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.admission.Redispatch

/-! Track a deferred request or a parent awaiting a synchronous return
    across notifications. Inbox delivery assumes no live chat on this
    chain at the start. Later messages inherit that fact. Assume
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

/-- These notifications cannot introduce a new pending callback or
    recreate an ID that the host has already answered. Withdrawal can
    turn a live callback into an orphan until the host replies. -/
def NoNew (out s : State A E) : Prop :=
  (∀ (k : UInt64) (w : Runvil.Extracted.Waiting A), out.effects.outstanding[k]? = some (some w) →
    s.effects.outstanding[k]? = some (some w)) ∧
  ∀ k : UInt64, s.effects.outstanding[k]? = none → out.effects.outstanding[k]? = none

private theorem withdrawn (s : State A E) (j : UInt32) (k : UInt64) :
    Round.Live s.view j k → NoNew (interrupted s j k) s := by
  rintro ⟨r, debug, active⟩
  constructor
  · intro id w live
    by_cases same : k = id
    · simp [interrupted, same] at live
    · simpa [interrupted, Std.HashMap.getElem?_insert, same] using live
  · intro id absent
    have other : k ≠ id := by
      rintro rfl
      simp [State.view, absent] at active
    simp [interrupted, Std.HashMap.getElem?_insert, other, absent]

private theorem resume_other (h : Hooks A E) (s : State A E) (i j : UInt32)
    (other : i ≠ j) (a : Response A E) (verdict : Except E Unit) (out : State A E)
    (run : resume h s j a = ok (verdict, out)) : watch out i = watch s i ∧ NoNew out s := by
  have rev := Ne.symm other
  by_cases blocked : ¬ ∃ r, (s.chains.states j).suspended = some r ∧ r.answer = none
  · obtain ⟨e, failed⟩ := wake_refused h.internal h.queued s.waiting j a
      (fun r active empty => blocked ⟨r, active, empty⟩)
    simp only [resume, failed, bind, Except.bind] at run
    cases run
    exact ⟨rfl, ⟨fun _ _ h => h, fun _ h => h⟩⟩
  · obtain ⟨r, active, empty⟩ := Classical.byContradiction blocked
    obtain ⟨next, _, _, _, woke⟩ := wake_exact h.internal h.queued s.waiting j a r active empty
    simp only [resume, woke, bind, Except.bind] at run
    cases run
    refine ⟨?_, ⟨fun _ _ h => h, fun _ h => h⟩⟩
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
    (run : route h s task text = ok (verdict, out)) : watch out i = watch s i ∧ NoNew out s := by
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
        simpa [watch, stopped, Arena.put, write, other, NoNew] using
          resume_other h _ i j other _ _ _ run
      · rw [selected.2 idle] at run
        simpa [watch, stopped, Arena.put, write, other, NoNew] using
          resume_other h _ i j other _ _ _ run
    | none =>
      have free := (no_reader task _).mp chosen
      obtain ⟨winner, first, valid⟩ := Round.first_live s.view task
      cases winner with
      | none =>
        obtain ⟨_, pushed, _⟩ := fallback h s task text free valid
        rw [pushed] at run
        cases run
        exact ⟨rfl, ⟨fun _ _ h => h, fun _ h => h⟩⟩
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
          refine ⟨?_, withdrawn s j k valid.1.2⟩
          simp [watch, interrupted, Arena.put, write, other, Ne.symm other]
        · obtain ⟨_, rejected⟩ := chat_rejected h s task text free j k first
            (fun r openSlot empty => active ⟨r, openSlot, empty⟩)
          rw [rejected] at run
          cases run
          exact ⟨rfl, withdrawn s j k valid.1.2⟩

end Runvil.Suspended.Routing

namespace Runvil.Deferred
open Suspended Tasks Tasks.Delivery
open DispatchReply (State Payload)
variable {E : Type}

/-- The receipt proof keeps tool call sites in the effect payload.
    The routing proof uses opaque payloads for these fields. Map the
    pending entries with the same projection before and after the reply.
    This map is a mathematical view, never a scheduler operation. -/
private def entry {A : Type} (project : Apply.Data A → Payload E)
    (w : Extracted.Waiting (Apply.Data A)) : Extracted.Waiting (Payload E) :=
  ⟨w.chain, match w.resume with
    | .Infer r d => .Infer r (d.map project)
    | .Chat r d => .Chat r (d.map project)
    | .Render x => .Render (project x)
    | .ToolCall t => .ToolCall ⟨project t.metadata, ⟨project t.access.value, t.access.id⟩, t.changes_files⟩
    | .Vfs x => .Vfs (project x)
    | .ToolVfs => .ToolVfs
    | .Timer x => .Timer (project x)⟩

def fileView {A : Type}
    (project : Apply.Data A → Payload E)
    (s : Apply.State A (Payload E) (State E)) : State E :=
  {s.rest with effects := ⟨s.effects.outstanding.map (fun _ => Option.map (entry project)),
    s.effects.issued, s.effects.withdrawn, s.effects.next_effect, s.effects.next_round⟩}

/-- File results, including errors and drops, leave every suspended
    caller unchanged. The table loses just this file ID in both views. -/
theorem file_reply {A : Type}
    (project : Apply.Data A → Payload E)
    (h : Apply.Handlers A (Payload E) (State E))
    (finish : Receipts.Finish A (Payload E) (State E))
    (s : Apply.State A (Payload E) (State E)) (k : UInt64) (chain : UInt32)
    (reply : Receipts.Payment A) (active : s.phase = .Running)
    (file : s.effects.outstanding[k]? = some (some ⟨chain, .ToolVfs⟩)) :
    (fileView project s).effects.outstanding[k]? = some (some ⟨chain, .ToolVfs⟩) ∧
    ∃ next, Public.resume (Apply.router h finish) ⟨s⟩ k reply.reply = .ok ⟨next⟩ ∧
      (∀ i, Routing.watch (fileView project next) i = Routing.watch (fileView project s) i) ∧
      ∀ j : UInt64, (fileView project next).effects.outstanding[j]? =
        if k = j then none else (fileView project s).effects.outstanding[j]? := by
  refine ⟨by simp [fileView, file, entry], _, Receipts.paid h finish s k chain reply (by simp [active]) file, fun _ => rfl, ?_⟩
  intro j
  by_cases eq : k = j
  · subst j; simp [fileView, Router.paid]
  · simp [fileView, Router.paid, Std.HashMap.getElem?_erase, eq]

/-- An interval between scheduler turns. The state entering a child
    notification already has the child's new status. The cost counts
    task-path elements copied by timer recovery and child notification,
    excluding message handling and publication of results. Check for
    an overlapping chat only in the initial state. In resume, rest
    projects the non-effect fields and the returned effect table wins. -/
inductive Notifications (i : UInt32) (allowed : Timers.Hooks E → Prop) : State E → State E → Nat → Prop where
  | start (s) : Notifications i allowed s s 0
  | message {s m out n} (h : Routing.Hooks (Payload E) E) (task text verdict) :
      Notifications i allowed s m n →
      (∀ k, ¬Round.Live s.view i k) →
      Routing.route h m task text = .ok (verdict, out) →
      Notifications i allowed s out n
  | orphan {s m n} {R : Type} (h : Router.Hooks (Payload E) (Payload E) (State E) E R)
      (k : UInt64) (answer : R) (next : Router.Scheduler (Payload E) (Payload E) (State E) E) :
      Notifications i allowed s m n → m.effects.outstanding[k]? = some none →
      Router.resume h ⟨m.effects, .Running, m⟩ k answer = .ok next →
      Notifications i allowed s {next.rest with effects := next.effects} n
  | receipt {s n} {A : Type}
      (project : Apply.Data A → Payload E)
      (h : Apply.Handlers A (Payload E) (State E))
      (finish : Receipts.Finish A (Payload E) (State E))
      (m next : Apply.State A (Payload E) (State E)) (k : UInt64) (chain : UInt32)
      (reply : Receipts.Payment A) :
      Notifications i allowed s (fileView project m) n → m.phase = .Running →
      m.effects.outstanding[k]? = some (some ⟨chain, .ToolVfs⟩) →
      Public.resume (Apply.router h finish) ⟨m⟩ k reply.reply = .ok ⟨next⟩ →
      Notifications i allowed s (fileView project next) n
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
    Routing.watch out i = Routing.watch s i ∧ n = 0 ∧ Routing.NoNew out s := by
  induction history with
  | start => exact ⟨rfl, rfl, ⟨fun _ _ h => h, fun _ h => h⟩⟩
  | @message m out n h task text verdict _ quiet run ih =>
    have same : m.chains.states i = s.chains.states i := congrArg Prod.fst ih.1
    have inactive : ∀ k, ¬Round.Live m.view i k := by
      rintro k ⟨r, debug, live⟩
      exact quiet k ⟨r, debug, ih.2.2.1 k _ live⟩
    have kept := Routing.message h m i (by
      rcases parked with saved | ⟨saved, _⟩ <;> simp [same, saved]) inactive task text verdict out run
    exact ⟨kept.1.trans ih.1, ih.2.1, ⟨fun k w live => ih.2.2.1 k w (kept.2.1 k w live),
      fun k missing => kept.2.2 k (ih.2.2.2 k missing)⟩⟩
  | @orphan m n R h k answer next _ dead run ih =>
    rw [Router.discard h _ k answer (by simp) dead] at run
    cases run
    refine ⟨ih.1, ih.2.1, ⟨?_, ?_⟩⟩
    · intro id w live
      apply ih.2.2.1 id w
      by_cases same : k = id
      · simp [Router.paid, same] at live
      · simpa [Router.paid, Std.HashMap.getElem?_erase, same] using live
    · intro id absent
      simp [Router.paid, Std.HashMap.getElem?_erase, ih.2.2.2 id absent]
  | @receipt n A project h finish m next k chain reply _ active file run ih =>
    obtain ⟨_, actual, paid, same, erased⟩ := file_reply project h finish m k chain reply active file
    rw [paid] at run
    cases run
    refine ⟨(same i).trans ih.1, ih.2.1, ⟨?_, ?_⟩⟩
    · intro id w live
      rw [erased] at live
      split at live
      · contradiction
      · exact ih.2.2.1 id w live
    · intro id missing
      rw [erased, ih.2.2.2 id missing, ite_self]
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

/-- A late reply removes the withdrawn effect without waking Lua. After
    any further modeled notifications, another reply triggers the
    scheduler's unknown-ID failure before any answer callback runs.
    Both replies are observed while the scheduler is still running. -/
theorem duplicate {i : UInt32} {s : State E} {n : Nat} {R : Type}
    (h : Router.Hooks (Payload E) (Payload E) (State E) E R)
    (k : UInt64) (answer again : R) (orphan : s.effects.outstanding[k]? = some none)
    (p : Payload E) {allowed : Timers.Hooks E → Prop}
    (parked : (s.chains.states i).parked = some (.Deferred p) ∨
      ((s.chains.states i).parked = some (.Simple p) ∧ ∀ h, allowed h → h.blocked i p = .Call))
    (out : State E)
    (later : Notifications i allowed
      {s with effects := {s.effects with outstanding := s.effects.outstanding.erase k}} out n) :
    let before := Router.Scheduler.mk s.effects (.Running : Router.Phase E) s
    let now := Router.Scheduler.mk out.effects (.Running : Router.Phase E) out
    Router.resume h before k answer = .ok (Router.paid before k) ∧
    Routing.watch out i = Routing.watch s i ∧ n = 0 ∧
    ∃ msg, Router.resume h now k again =
      h.finish (Router.paid now k) (.error (h.internal msg)) := by
  intro before now
  obtain ⟨same, cost, _, absent⟩ := unchanged later p parked
  refine ⟨Router.discard h before k answer (by simp [before]) orphan, same, cost, ?_⟩
  exact Router.unknown h now k again (by simp [now]) (absent k (by simp))

/-- Deferred work retains the same suspended answer slot and payload.
    No extra ready turn or admission ticket is created for it, nor is
    the existing ticket consumed. No timer or child task ID is copied.
    No new callback can appear and no paid ID is recreated. -/
theorem preserved {i : UInt32} {s out : State E} {n : Nat}
    (history : Interval i s out n) (p : Payload E)
    (parked : (s.chains.states i).parked = some (.Deferred p)) :
    Routing.watch out i = Routing.watch s i ∧ n = 0 ∧ Routing.NoNew out s := by
  exact unchanged history p (.inl parked)

/-- Neither another child's completion, a timer nor inbox traffic can
    supply the synchronous return. The parent cannot gain a turn or a
    resumption ticket and its answer slot is unchanged. No new callback
    can appear and no paid ID is recreated. -/
theorem parent {i : UInt32} {s out : State E} {n : Nat} (p : Payload E)
    (history : Notifications i (fun h => h.blocked i p = .Call) s out n)
    (parked : (s.chains.states i).parked = some (.Simple p)) :
    Routing.watch out i = Routing.watch s i ∧ n = 0 ∧ Routing.NoNew out s := by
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
  obtain ⟨kept, cost, _⟩ := parent p history parked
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
