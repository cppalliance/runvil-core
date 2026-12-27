import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.DispatchReply
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.chain.Arena

/-! The only production call to TaskArena::idle follows a reply to an
    empty inbox. It precedes park_on_inbox's InboxWaiting report. Model
    prior increments as a subsequence of successful stamps. The current
    increment needs no report yet, even if its report will hit the limit.
    This connection assumes the driver observes cancellation before another
    dispatch and no other writes to next_idle. -/
namespace Runvil.IdleCapacity
open Tasks Tasks.Delivery

/-- Replay just the u64 writes, allowing wraparound in the model. -/
def rank (tasks : List TaskId) : UInt64 :=
  tasks.foldl (fun n _ => n + 1) 0

structure History {V : Type} (chains : ChainCapacity.Arena) (b : Emitter.EventBuffer V)
    (grants waits : List TaskId) (next : UInt64) : Prop where
  started : ChainCapacity.Reachable chains
  owned : grants ⊆ chains.chains
  paid : (Emitter.Limit.emitted ⟨b, false⟩ grants).exhausted = none
  reports : waits.Sublist grants
  writes : next = rank waits

variable {V E : Type} {chains : ChainCapacity.Arena} {b : Emitter.EventBuffer V}
  {grants waits : List TaskId} {next : UInt64}

private theorem exact_rank (xs : List TaskId) (n : UInt64)
    (room : n.toNat + xs.length < 2^64) :
    (xs.foldl (fun k _ => k + 1) n).toNat = n.toNat + xs.length := by
  induction xs generalizing n with
  | nil => simp
  | cons x xs ih =>
    rw [List.length_cons] at room ⊢
    have inc : (n + 1).toNat = n.toNat + 1 := by
      rw [UInt64.toNat_add]
      exact Nat.mod_eq_of_lt (show n.toNat + 1 < 2^64 by omega)
    rw [List.foldl_cons, ih, inc] <;> omega

/-- The chain limit bounds distinct emitters even when chains share a
    task. The grant limit then bounds every prior increment combined. -/
theorem room (past : History chains b grants waits next) :
    next.toNat = waits.length ∧ next.toNat + 1 < 2^64 := by
  have bound := ChainCapacity.grants_bound past.started b grants past.owned past.paid
  have sub := past.reports.length_le
  rw [past.writes, rank, exact_rank waits 0 (by rw [UInt64.toNat_zero]; omega)]
  simp only [UInt64.toNat_zero, Nat.zero_add]
  exact ⟨trivial, by omega⟩

/-- A reply may still park safely even when its own waiting report
    will be the first refusal. No successful future stamp is assumed. -/
theorem increment (a : Arena E) (task : TaskId) (e : Entry E)
    (past : History chains b grants waits a.next_idle)
    (found : a.entries task = some e) (state : e.state = .Running) :
    Idle.idle a task = .ok (Idle.park a task e) ∧
    (Idle.park a task e).next_idle.toNat = waits.length + 1 ∧
    (Idle.park a task e).next_idle = rank (waits ++ [task]) := by
  obtain ⟨count, limit⟩ := room past
  refine ⟨Idle.idle_running a task e found state limit, ?_, ?_⟩
  · change (a.next_idle + 1).toNat = _
    rw [UInt64.toNat_add, ← count]
    exact Nat.mod_eq_of_lt limit
  · change a.next_idle + 1 = _
    rw [past.writes, rank, rank, List.foldl_append]
    rfl

open DispatchReply

/-- Follow owner notification through an empty inbox. The history
    describes the arena after notification, so the argument covers
    both immediate delivery to a waiter and an unclaimed reply. -/
theorem dispatch_empty (h : DispatchReply.Hooks E) (s after : DispatchReply.State E)
    (i : ChainIndex) (text : String) (e current : Entry E)
    (other : h.taskOf i ≠ h.main)
    (found : s.tasks.entries (h.taskOf i) = some e) (state : e.state = .Running)
    (woke : notify h (posted h s (h.taskOf i) text e) e.owner (h.taskOf i) =
      .ok (.ok (), after))
    (empty : after.inboxes.pending (h.taskOf i) = [])
    (held : after.tasks.entries (h.taskOf i) = some current) (live : current.state = .Running)
    (past : History chains b grants waits after.tasks.next_idle) :
    let task := h.taskOf i
    let waiting := Idle.park after.tasks task current
    waiting.next_idle.toNat = waits.length + 1 ∧
      ∃ boxes, Inbox.Update after.inboxes boxes task [] ∧
        dispatch h s i text = (do
          let parked ← h.park { after with tasks := waiting, inboxes := boxes } i
          let capped ← h.cap parked task
          Except.ok (Except.ok (), capped)) := by
  obtain ⟨boxes, update, sent⟩ := notify_succeeded h s i text e other found state after woke
  obtain ⟨idle, count, _⟩ := increment after.tasks (h.taskOf i) current past held live
  rw [empty] at sent update
  refine ⟨count, boxes, update, ?_⟩
  simp only [sent, List.head?_nil, idle]
  rfl

end Runvil.IdleCapacity
