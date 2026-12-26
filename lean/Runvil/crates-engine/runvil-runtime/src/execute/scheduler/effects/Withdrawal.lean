import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Model

/-! Properties of the withdrawal list read before each step drains it. -/
namespace Runvil.Table

/-- An answer between withdrawal and reporting suppresses that ID. -/
theorem withdrawal_iff (s : Table) (i : Nat) :
    i ∈ s.withdrawals ↔ i ∈ s.withdrawn ∧ i ∈ s.outstanding := by
  simp [withdrawals]

/-- Reading a step consumes the report. A later teardown can list the same
    ID again if the caller still owes its answer. -/
theorem step_clears_report (s : Table) :
    (s.advance .step).withdrawals = [] := by
  simp [withdrawals, advance]

-- IDs in the queue can outlive their outstanding entry. They cannot be
-- awaited again, even when a new issue grows the table.
private structure Valid (s : Table) : Prop where
  unique : s.outstanding.Nodup
  bound : ∀ i ∈ s.outstanding, i < s.nextId
  live : ∀ i ∈ s.awaited, i ∈ s.outstanding
  once : s.withdrawn.Nodup
  retired : ∀ i ∈ s.withdrawn, i < s.nextId ∧ i ∉ s.awaited

private theorem Valid.advance {s : Table} (h : Valid s) (a : Action) :
    Valid (s.advance a) := by
  cases a with
  | issue =>
    have freshId : s.nextId ∉ s.outstanding := fun hi => Nat.lt_irrefl _ (h.bound _ hi)
    refine ⟨List.nodup_cons.mpr ⟨freshId, h.unique⟩, ?_, ?_, h.once, ?_⟩
    · simp only [Table.advance, List.mem_cons]
      rintro i (rfl | hi)
      · exact Nat.lt_succ_self _
      · exact Nat.lt_succ_of_lt (h.bound _ hi)
    · simp only [Table.advance, List.mem_cons]
      exact fun i hi => hi.imp_right (h.live i)
    · intro i hi
      obtain ⟨lt, absent⟩ := h.retired i hi
      exact ⟨Nat.lt_succ_of_lt lt, by simp [Table.advance, Nat.ne_of_lt lt, absent]⟩
  | arrive j =>
    refine ⟨List.Pairwise.filter _ h.unique, ?_, ?_, h.once, ?_⟩
    · exact fun i hi => h.bound i (List.mem_filter.mp hi).1
    · simp only [Table.advance, List.mem_filter]
      exact fun i hi => hi.imp_left (h.live i)
    · intro i hi
      obtain ⟨lt, absent⟩ := h.retired i hi
      exact ⟨lt, by simp [Table.advance, absent]⟩
  | orphan j =>
    simp only [Table.advance]
    split
    · rename_i waiting
      have newId : j ∉ s.withdrawn := fun hj => (h.retired j hj).2 waiting
      refine ⟨h.unique, h.bound, ?_, List.nodup_cons.mpr ⟨newId, h.once⟩, ?_⟩
      · exact fun i hi => h.live i (List.mem_filter.mp hi).1
      · intro i hi
        rcases List.mem_cons.mp hi with rfl | old
        · exact ⟨h.bound _ (h.live _ waiting), by simp⟩
        · obtain ⟨lt, absent⟩ := h.retired i old
          exact ⟨lt, by simp [absent]⟩
    · exact h
  | orphanAll =>
    exact ⟨h.unique, h.bound, by simp [Table.advance], h.unique,
      fun i hi => ⟨h.bound i hi, by simp [Table.advance]⟩⟩
  | step => exact ⟨h.unique, h.bound, h.live, by simp [Table.advance], by simp [Table.advance]⟩

private theorem valid_run (actions : List Action) : Valid (run {} actions) := by
  suffices ∀ s : Table, Valid s → Valid (s.run actions) from
    this {} (by constructor <;> simp)
  induction actions with
  | nil => exact fun _ h => h
  | cons a _ ih => exact fun s h => ih _ (h.advance a)

/-- A single report is strictly increasing, so no ID appears twice, even
    after repeated orphan requests or a teardown of earlier orphans. -/
theorem withdrawals_increasing (actions : List Action) :
    (run {} actions).withdrawals.Pairwise (· < ·) := by
  let s := run {} actions
  have once : s.withdrawals.Nodup :=
    (List.mergeSort_perm _ _).nodup_iff.mpr (List.Pairwise.filter _ (valid_run actions).once)
  have ordered : s.withdrawals.Pairwise (· ≤ ·) := by
    unfold withdrawals
    exact (List.pairwise_mergeSort (le := fun a b : Nat => decide (a ≤ b))
      (by simp; omega) (by simp; omega) _).imp (by simp)
  exact (ordered.and once).imp fun h => Nat.lt_of_le_of_ne h.1 h.2

/-- Reported IDs remain outstanding but cannot resume a chain. -/
theorem reported_orphan (actions : List Action) (i : Nat)
    (reported : i ∈ (run {} actions).withdrawals) :
    (run {} actions).arrival i = .orphaned := by
  obtain ⟨queued, owed⟩ := (withdrawal_iff _ _).mp reported
  simp [arrival, owed, ((valid_run actions).retired i queued).2]

end Runvil.Table
