import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Arrive
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Ending

namespace Runvil.Extracted

variable {A I : Type}

/-- The extracted retain closure is read-only and keeps exactly unpaid IDs. -/
theorem keep_exact (m : Entries A) (i : UInt64) :
    keep m i = (m.contains i, m) := rfl

def report (t : EffectTable (Entries A) I) : List UInt64 :=
  (t.withdrawn.toList.filter t.outstanding.contains).mergeSort

/-- Drain both queues while preserving counters and the complete map. -/
theorem take_step_exact (t : EffectTable (Entries A) I) :
    t.take_step = .ok ((t.issued, (report t).toArray),
      { t with issued := #[], withdrawn := #[] }) := by
  change Except.ok ((t.issued, (t.withdrawn.filter t.outstanding.contains).toList.mergeSort.toArray),
      { t with issued := #[], withdrawn := #[] }) = _
  rw [Array.toList_filter]
  rfl

theorem reported_iff (t : EffectTable (Entries A) I) (i : UInt64) :
    i ∈ report t ↔ i ∈ t.withdrawn ∧ i ∈ t.outstanding := by
  simp [report]

theorem report_sorted (t : EffectTable (Entries A) I) :
    (report t).Pairwise (· ≤ ·) := by
  unfold report
  exact (List.pairwise_mergeSort (le := fun x y : UInt64 => decide (x ≤ y))
    (by simp; exact fun _ _ _ => UInt64.le_trans)
    (by simp; exact UInt64.le_total) _).imp (by simp)

theorem all_answered_iff (t : EffectTable (Entries A) I) :
    t.all_answered = .ok true ↔ ∀ i : UInt64, i ∉ t.outstanding := by
  simp [EffectTable.all_answered, Lib.isEmpty, Std.HashMap.isEmpty_iff_forall_not_mem]

/-- Link the extracted completion test to the model, including orphaned IDs. -/
theorem poll_refines (t : EffectTable (Entries A) I) (s : Table)
    (agree : Agrees (fun m i => m[i]?) t.outstanding s)
    (fits : ∀ i ∈ s.outstanding, i < 2^64) (result : α) :
    t.all_answered = .ok true ↔ s.poll result = some result := by
  have mem (i : UInt64) : i ∈ t.outstanding ↔ i.toNat ∈ s.outstanding := by
    have eq := agree i
    rw [Std.HashMap.mem_iff_isSome_getElem?]
    by_cases h : i.toNat ∈ s.outstanding <;>
      cases entry : t.outstanding[i]? with
      | none => simp [entry, classify, Table.arrival, h] at eq ⊢ <;> split at eq <;> contradiction
      | some v => cases v <;> simp [entry, classify, Table.arrival, h] at eq ⊢
  rw [all_answered_iff]
  simp only [Table.poll, List.isEmpty_iff, List.eq_nil_iff_forall_not_mem, mem]
  constructor
  · intro no
    have h : ∀ n, n ∉ s.outstanding := by
      intro n hn
      apply no (UInt64.ofNat n)
      simpa [Nat.mod_eq_of_lt (fits n hn)] using hn
    simp [h]
  · intro h i
    split at h
    · exact ‹∀ n, n ∉ s.outstanding› i.toNat
    · contradiction

end Runvil.Extracted
