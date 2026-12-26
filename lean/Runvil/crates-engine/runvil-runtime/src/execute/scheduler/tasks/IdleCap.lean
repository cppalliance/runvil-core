import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.Idle

/-! The selector is a source-checked model of TaskArena::idle_longest_past.
    extract_idle.py guards that method and its caller. StampSorting is any
    permutation ordered by stamp, including unstable sorts with ties.
    Task liveness and closing the selected entry use extracted methods. -/
namespace Runvil.Tasks.IdleCap
open Delivery

abbrev Candidate := UInt64 × TaskId
abbrev Table (E : Type) := List (TaskId × Entry E)
variable {E : Type}

def candidates (xs : Table E) : List Candidate :=
  xs.filterMap fun (t, e) => match e.state with
    | .Idle stamp => some (stamp, t)
    | _ => none

def parent (xs : Table E) (taskOf : ChainIndex → TaskId) (t : TaskId) : Bool :=
  xs.any fun (_, e) =>
    e.state.is_live.toOption == some true && taskOf e.owner == t

theorem parent_iff (xs : Table E) (taskOf : ChainIndex → TaskId) (t : TaskId) :
    parent xs taskOf t = true ↔
    ∃ id e, (id, e) ∈ xs ∧ (e.state = .Running ∨ ∃ stamp, e.state = .Idle stamp) ∧
      taskOf e.owner = t := by
  have live (state : EntryState) : state.is_live.toOption = some true ↔
      state = .Running ∨ ∃ stamp, state = .Idle stamp := by
    cases state <;> simp [EntryState.is_live, Except.toOption]
  simp [parent, List.any_eq_true, live]

structure StampSort where
  run : List Candidate → List Candidate
  perm : ∀ xs, (run xs).Perm xs
  ordered : ∀ xs, (run xs).Pairwise fun a b => a.1 ≤ b.1

/-- One concrete witness for the sort contract. Selection does not rely
    on this algorithm's tie breaking. -/
def byStamp : StampSort :=
  let le := fun a b : Candidate => decide (a.1 ≤ b.1)
  { run := fun xs => xs.mergeSort le
    perm := fun xs => List.mergeSort_perm xs le
    ordered := fun xs => by
      have trans : ∀ a b c, le a b → le b c → le a c := by
        simp only [le, decide_eq_true_eq]
        exact fun _ _ _ => UInt64.le_trans
      have total : ∀ a b, (le a b || le b a) = true := by
        simp only [le, Bool.or_eq_true, decide_eq_true_eq]
        exact fun a b => UInt64.le_total a.1 b.1
      simpa [le] using List.pairwise_mergeSort trans total xs }

def choose (owns : TaskId → Bool) (xs : List Candidate) : Option Candidate :=
  (xs.find? fun p => !owns p.2).or xs.head?

def select (sort : StampSort) (xs : Table E) (taskOf : ChainIndex → TaskId)
    (cap : Nat) (except : TaskId) : Option Candidate :=
  let idle := candidates xs
  if idle.length ≤ cap then none
  else choose (parent xs taskOf) (sort.run (idle.filter fun p => p.2 != except))

/-- Prefer a task without live children. Within the same category,
    prefer the task that became idle earlier. -/
def Preferred (owns : TaskId → Bool) (winner other : Candidate) : Prop :=
  (owns winner.2 = true → owns other.2 = true) ∧
  (owns winner.2 = owns other.2 → winner.1 ≤ other.1)

private theorem choice (owns : TaskId → Bool) (xs : List Candidate) (winner : Candidate)
    (ordered : xs.Pairwise fun a b => a.1 ≤ b.1) (picked : choose owns xs = some winner) :
    winner ∈ xs ∧ ∀ other ∈ xs, Preferred owns winner other := by
  unfold choose at picked
  cases h : xs.find? (fun p => !owns p.2) with
  | none =>
    rw [h] at picked
    obtain ⟨rest, rfl⟩ := List.head?_eq_some_iff.mp picked
    simp [List.find?_eq_none] at h
    refine ⟨by simp, ?_⟩
    intro other mem
    rcases List.mem_cons.mp mem with rfl | tail
    · simp [Preferred]
    · exact ⟨fun _ => h.2 other.1 other.2 tail, fun _ => (List.pairwise_cons.mp ordered).1 other tail⟩
  | some item =>
    simp [h] at picked
    subst item
    obtain ⟨leaf, before, after, rfl, prior⟩ := List.find?_eq_some_iff_append.mp h
    simp at leaf prior
    refine ⟨by simp, ?_⟩
    intro other mem
    rcases List.mem_append.mp mem with earlier | later
    · simp [Preferred, leaf, prior other.1 other.2 earlier]
    rcases List.mem_cons.mp later with rfl | tail
    · simp [Preferred]
    · exact ⟨by simp [leaf], fun _ =>
        (List.pairwise_cons.mp (List.pairwise_append.mp ordered).2.1).1 other tail⟩

variable (sort : StampSort) (xs : Table E) (taskOf : ChainIndex → TaskId)
    (cap : Nat) (except : TaskId)

/-- For distinct idle task IDs and a positive cap, being over the cap
    always leaves another task to close, even after excluding the replier. -/
theorem no_close_iff (positive : 0 < cap) (unique : ((candidates xs).map Prod.snd).Nodup) :
    select sort xs taskOf cap except = none ↔ (candidates xs).length ≤ cap := by
  unfold select
  dsimp only
  split
  · simp [*]
  rename_i over
  have nonempty : (candidates xs).filter (fun p => p.2 != except) ≠ [] := by
    intro empty
    generalize candidates xs = cs at *
    match cs with
    | [] => simp at over
    | [_] => simp at over; omega
    | a :: b :: rest =>
      simp [List.filter_eq_nil_iff] at empty
      simp [List.nodup_cons, empty.1, empty.2.1] at unique
  have existsOne : sort.run ((candidates xs).filter (fun p => p.2 != except)) ≠ [] := by
    intro bad
    have perm := sort.perm ((candidates xs).filter (fun p => p.2 != except))
    rw [bad] at perm
    exact nonempty (by simpa using perm)
  simp [over, choose, existsOne]

theorem selection (winner : Candidate)
    (picked : select sort xs taskOf cap except = some winner) :
    cap < (candidates xs).length ∧ winner ∈ candidates xs ∧ winner.2 ≠ except ∧
      ∀ other ∈ candidates xs, other.2 ≠ except → Preferred (parent xs taskOf) winner other := by
  unfold select at picked
  dsimp only at picked
  split at picked
  · contradiction
  rename_i over
  obtain ⟨mem, best⟩ := choice _ _ _ (sort.ordered _) picked
  have keep := List.mem_filter.mp ((sort.perm _).mem_iff.mp mem)
  refine ⟨Nat.lt_of_not_ge over, keep.1, by simpa using keep.2, ?_⟩
  intro other present notExcept
  exact best other ((sort.perm _).mem_iff.mpr (List.mem_filter.mpr ⟨present, by simpa⟩))

/-- Link the selected ID to the extracted arena mutation. Closing changes
    only this task's state and clock and preserves its latest outcome. -/
theorem close_selected (a : Arena E)
    (same : ∀ t e, (t, e) ∈ xs → a.entries t = some e) (winner : Candidate)
    (picked : select sort xs taskOf cap except = some winner) :
    winner.2 ≠ except ∧ ∃ e, a.entries winner.2 = some e ∧ e.state = .Idle winner.1 ∧
      Idle.close a winner.2 = .ok (some e.backing, a.put winner.2 (Idle.closed e)) := by
  obtain ⟨_, hit, safe, _⟩ := selection sort xs taskOf cap except winner picked
  obtain ⟨⟨t, e⟩, mem, value⟩ := List.mem_filterMap.mp hit
  cases state : e.state <;> simp [state] at value
  subst winner
  exact ⟨safe, e, same t e mem, state, Idle.close_idle a t e (same t e mem) _ state⟩

end Runvil.Tasks.IdleCap
