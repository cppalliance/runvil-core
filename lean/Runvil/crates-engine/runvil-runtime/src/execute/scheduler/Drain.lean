import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Resume
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Teardown
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Report

namespace Runvil.Router
open Runvil.Extracted

variable {A I S E R : Type}

/-- Sequence of actual resume calls up to the next completion test. -/
def replies (h : Hooks A I S E R) (s : Scheduler A I S E) :
    List (UInt64 × R) → M (Scheduler A I S E)
  | [] => .ok s
  | (i, r) :: rest => do replies h (← resume h s i r) rest

/-- Scheduler::end returns immediately if a result is already decided. -/
def Stable (h : Hooks A I S E R) : Prop :=
  ∀ s result e, s.phase = .Ending result → h.finish s (.error e) = .ok s

private theorem drain_keys (h : Hooks A I S E R) (stable : Stable h)
    (s : Scheduler A I S E) (result : Except E String) (ending : s.phase = .Ending result)
    (cleared : ∀ i : UInt64, (s.effects.outstanding[i]?).join = none)
    (answers : List (UInt64 × R)) :
    ∃ final, replies h s answers = .ok final ∧ final.phase = .Ending result ∧
      final.effects.issued = s.effects.issued ∧ final.effects.withdrawn = s.effects.withdrawn ∧
      ∀ j : UInt64, j ∈ final.effects.outstanding ↔
        j ∈ s.effects.outstanding ∧ j ∉ answers.map Prod.fst := by
  induction answers generalizing s with
  | nil => exact ⟨s, rfl, ending, rfl, rfl, by simp⟩
  | cons a rest ih =>
    obtain ⟨i, r⟩ := a
    have active : s.phase ≠ .Done := by simp [ending]
    have step : resume h s i r = .ok (paid s i) := by
      cases found : s.effects.outstanding[i]? with
      | none =>
        obtain ⟨_, eq⟩ := unknown h s i r active found
        exact eq.trans (stable _ result _ ending)
      | some entry =>
        have empty := cleared i
        rw [found] at empty
        change entry = none at empty
        exact discard h s i r active (empty ▸ found)
    have still : ∀ j : UInt64, ((paid s i).effects.outstanding[j]?).join = none := by
      intro j
      simp only [paid, Std.HashMap.getElem?_erase]
      split
      · rfl
      · exact cleared j
    obtain ⟨final, ok, phase, issued, withdrawn, keys⟩ := ih (paid s i) ending still
    rw [replies, step]
    refine ⟨final, ok, phase, issued, withdrawn, ?_⟩
    intro j
    rw [keys]
    simp [paid, Std.HashMap.mem_erase, and_assoc, and_left_comm, and_comm, ne_comm]

/-- The cancellation report keeps same-step issues, reports every unpaid ID
    once in order and empties both queues. Even with duplicate or stray
    answers, the next poll has no new output and requires every unpaid ID. -/
theorem completion_after_teardown (h : Hooks A I S E R) (stable : Stable h)
    (t : EffectTable (Entries A) I) (result : Except E String) (rest : S)
    (answers : List (UInt64 × R)) :
    ∃ cleared waiting ids final,
      t.orphan_all = .ok cleared ∧
      cleared.take_step = .ok ((t.issued, ids), waiting) ∧
      ids.toList.Pairwise (· < ·) ∧ (∀ i, i ∈ ids ↔ i ∈ t.outstanding) ∧
      replies h ⟨waiting, .Ending result, rest⟩ answers = .ok final ∧
      final.phase = .Ending result ∧
      final.effects.take_step = .ok ((#[], #[]), final.effects) ∧
      (final.effects.all_answered = .ok true ↔
        ∀ i ∈ t.outstanding, i ∈ answers.map Prod.fst) := by
  let cleared := { t with outstanding := orphaned t.outstanding,
                          withdrawn := t.outstanding.keys.toArray }
  let waiting : EffectTable (Entries A) I := { cleared with issued := #[], withdrawn := #[] }
  have empty : ∀ i : UInt64, (waiting.outstanding[i]?).join = none := by
    intro i
    simp only [waiting, cleared, orphaned_lookup]
    split <;> rfl
  have same (i : UInt64) : i ∈ cleared.outstanding ↔ i ∈ t.outstanding := by
    rw [Std.HashMap.mem_iff_isSome_getElem?]
    simp only [cleared, orphaned_lookup]
    split <;> simp_all only [Option.isSome_some, Option.isSome_none, Bool.false_eq_true]
  obtain ⟨final, ok, phase, issued, withdrawn, keys⟩ := drain_keys h stable
    ⟨waiting, .Ending result, rest⟩ result rfl empty answers
  refine ⟨cleared, waiting, (report cleared).toArray, final, orphan_all_spec t,
    take_step_exact cleared, ?_, ?_, ok, phase, ?_, ?_⟩
  · rw [List.toList_toArray]
    have once : (report cleared).Nodup := by
      unfold report
      apply (List.mergeSort_perm _ _).nodup_iff.mpr
      apply List.Pairwise.filter
      simp only [cleared]
      exact Std.HashMap.nodup_keys
    exact ((report_sorted cleared).and once).imp fun h => UInt64.lt_of_le_of_ne h.1 h.2
  · intro i
    rw [List.mem_toArray, reported_iff, same]
    simp [cleared]
  · change final.effects.issued = #[] at issued
    change final.effects.withdrawn = #[] at withdrawn
    rw [take_step_exact]
    have eq : { final.effects with issued := #[], withdrawn := #[] } = final.effects := by
      rw [← issued, ← withdrawn]
    rw [eq]
    simp [report, issued, withdrawn]
  · rw [all_answered_iff]
    apply forall_congr'
    intro i
    rw [keys]
    change (¬ (i ∈ cleared.outstanding ∧ _)) ↔ _
    simp [same]

end Runvil.Router
