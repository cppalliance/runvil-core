import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Model

/-! The scheduler after it has decided a result, before the first Done.
    The cancel flag alone does not put the scheduler in this phase. -/
namespace Runvil.Table

/-- Teardown orphans every entry. No new effects may be issued while ending. -/
def drain (s : Table) (actions : List Action) : Table :=
  (s.advance .orphanAll).run actions

/-- The answer gate for Phase::Ending. The result is opaque and already fixed. -/
def poll (s : Table) (result : α) : Option α :=
  if s.outstanding.isEmpty then some result else none

/-- At teardown the caller is told about every unpaid ID, including IDs
    already withdrawn in a previous step. -/
theorem teardown_withdrawals (s : Table) (i : Nat) :
    i ∈ (s.advance .orphanAll).withdrawals ↔ i ∈ s.outstanding := by
  simp [withdrawals, advance]

/-- Once the run has decided its result, the next poll returns that result
    exactly when every ID owed at teardown has received an answer. Duplicates,
    unknown IDs and intervening step boundaries cannot pay another ID's debt. -/
theorem done_iff_all_answered (s : Table) (result : α) (actions : List Action)
    (closed : .issue ∉ actions) :
    (s.drain actions).poll result = some result ↔
      ∀ i ∈ s.outstanding, .arrive i ∈ actions := by
  have empty : (s.drain actions).outstanding = [] ↔
      ∀ i ∈ s.outstanding, .arrive i ∈ actions := by
    rw [List.eq_nil_iff_forall_not_mem]
    simp [drain, outstanding_iff _ _ actions (.inr closed), advance]
  simp [poll, empty]

/-- Pick any issue in the run. Even if a subsequent action withdraws that
    effect, completing the run requires an answer after this particular issue. -/
theorem done_requires_answer (s : Table) (result : α) (beforeEnd afterEnd : List Action)
    (closed : .issue ∉ afterEnd)
    (done : (((s.advance .issue).run beforeEnd).drain afterEnd).poll result = some result) :
    .arrive s.nextId ∈ beforeEnd ++ afterEnd := by
  rw [List.mem_append]
  by_cases paid : .arrive s.nextId ∈ beforeEnd
  · exact .inl paid
  · exact .inr ((done_iff_all_answered _ _ _ closed).mp done _ ((issue_until_answer s _).mpr paid))

end Runvil.Table
