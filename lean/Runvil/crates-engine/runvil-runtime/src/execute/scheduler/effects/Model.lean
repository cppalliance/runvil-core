/-! The ID-level projection of runvil-runtime's EffectTable for one run.
    Natural numbers model the Rust counter up to its first overflow. -/
namespace Runvil

inductive Action where
  | issue
  | arrive (id : Nat)
  | orphan (id : Nat)
  | orphanAll
  | step
  deriving DecidableEq

inductive Arrival where
  | awaited
  | orphaned
  | unknown
  deriving DecidableEq

structure Table where
  nextId : Nat := 0
  outstanding : List Nat := []
  awaited : List Nat := []
  issued : List Nat := []
  withdrawn : List Nat := []

namespace Table

/-- Classify an answer before removing its entry. Only an awaited answer
    carries a continuation the scheduler can apply. -/
def arrival (s : Table) (id : Nat) : Arrival :=
  if id ∈ s.outstanding then
    if id ∈ s.awaited then .awaited else .orphaned
  else .unknown

/-- Read these queues before applying the step that clears them. -/
def withdrawals (s : Table) : List Nat :=
  (s.withdrawn.filter (fun i => s.outstanding.contains i)).mergeSort

def advance (s : Table) : Action → Table
  | .issue => { s with
      nextId := s.nextId + 1
      outstanding := s.nextId :: s.outstanding
      awaited := s.nextId :: s.awaited
      issued := s.issued ++ [s.nextId] }
  | .arrive i => { s with
      outstanding := s.outstanding.filter (· != i)
      awaited := s.awaited.filter (· != i) }
  | .orphan i =>
      if i ∈ s.awaited then
        { s with awaited := s.awaited.filter (· != i), withdrawn := i :: s.withdrawn }
      else s
  | .orphanAll => { s with awaited := [], withdrawn := s.outstanding }
  | .step => { s with issued := [], withdrawn := [] }

def run (s : Table) (actions : List Action) : Table :=
  actions.foldl advance s

theorem next_monotone (s : Table) (a : Action) :
    s.nextId ≤ (s.advance a).nextId := by
  cases a <;> simp [advance] <;> split <;> simp

/-- In a run starting empty the next issue cannot overwrite an unpaid ID. -/
theorem fresh (actions : List Action) :
    let s := run {} actions
    s.nextId ∉ s.outstanding := by
  suffices bound : ∀ (s : Table), (∀ i ∈ s.outstanding, i < s.nextId) →
      ∀ i ∈ (s.run actions).outstanding, i < (s.run actions).nextId by
    exact fun h => Nat.lt_irrefl _ (bound {} (by simp) _ h)
  induction actions with
  | nil => exact fun _ h => h
  | cons a rest ih =>
    intro s h
    apply ih (s.advance a)
    cases a with
    | issue =>
      simp only [advance, List.mem_cons]
      rintro i (rfl | hi)
      · exact Nat.lt_succ_self _
      · exact Nat.lt_succ_of_lt (h _ hi)
    | arrive j =>
      intro i hi
      exact h i (List.mem_filter.mp hi).1
    | orphan j => simp only [advance]; split <;> exact h
    | orphanAll | step => exact h

/-- Only an ID's own answer can remove it. The ID cannot be issued in
    this interval if it is already allocated or if issuance has stopped. -/
theorem outstanding_iff (s : Table) (i : Nat) (actions : List Action)
    (fixed : i < s.nextId ∨ .issue ∉ actions) :
    i ∈ (s.run actions).outstanding ↔ i ∈ s.outstanding ∧ .arrive i ∉ actions := by
  induction actions generalizing s with
  | nil => simp [run]
  | cons a rest ih =>
    have keep : i < (s.advance a).nextId ∨ .issue ∉ rest :=
      fixed.imp (fun lt => Nat.lt_of_lt_of_le lt (next_monotone s a))
        (fun h mem => h (List.mem_cons_of_mem a mem))
    rw [show s.run (a :: rest) = (s.advance a).run rest from rfl, ih _ keep]
    cases a with
    | issue =>
      have lt : i < s.nextId := fixed.resolve_right (by simp)
      simp [advance, Nat.ne_of_lt lt]
    | arrive j => simp [advance, and_assoc]
    | orphan j => simp only [advance]; split <;> simp
    | orphanAll | step => simp [advance]

theorem issue_until_answer (s : Table) (actions : List Action) :
    s.nextId ∈ ((s.advance .issue).run actions).outstanding ↔
      .arrive s.nextId ∉ actions := by
  rw [outstanding_iff _ _ _ (.inl (Nat.lt_succ_self _))]
  simp [advance]

theorem duplicate_unknown (s : Table) (i : Nat) (allocated : i < s.nextId)
    (actions : List Action) :
    ((s.advance (.arrive i)).run actions).arrival i = .unknown := by
  simp only [arrival, outstanding_iff (s.advance (.arrive i)) i actions (.inl allocated)]
  simp [advance]

/-- Withdrawal permanently disables resumption, even across subsequent issues. -/
theorem withdrawn_never_awaited (s : Table) (i : Nat) (allocated : i < s.nextId)
    (actions : List Action) :
    ((s.advance (.orphan i)).run actions).arrival i ≠ .awaited := by
  suffices absent : ∀ (t : Table), i < t.nextId → i ∉ t.awaited →
      i ∉ (t.run actions).awaited by
    have h := absent (s.advance (.orphan i))
      (Nat.lt_of_lt_of_le allocated (next_monotone _ _))
      (by simp only [advance]; split <;> simp_all)
    simp [arrival, h]
    split <;> decide
  induction actions with
  | nil => exact fun _ _ h => h
  | cons a rest ih =>
    intro t lt h
    apply ih (t.advance a) (Nat.lt_of_lt_of_le lt (next_monotone _ _))
    cases a with
    | orphan j => simp only [advance]; split <;> simp [h]
    | _ => simp [advance, h, Nat.ne_of_lt lt]

end Table
end Runvil
