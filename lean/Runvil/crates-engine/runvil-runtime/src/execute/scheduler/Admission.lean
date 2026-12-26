import Std

/-! Successful Admission::plan, projected to chain IDs and slot holders.
The tree is fixed for the pass. For correspondence to Rust, ancestors must
list the owner and every enclosing chain once, holder IDs must be valid,
distinct task chains, and all counts must fit usize. The task-kind checks
succeed. Releases, queue mutation and task startup are outside this model. -/
namespace Runvil.Admission

structure Tree where
  ancestors : Nat → List Nat
  limit : Nat → Nat

inductive Candidate where
  | resume (chain holder : Nat)
  | spawn (task index : Nat)
  deriving DecidableEq

def Candidate.holder : Candidate → Nat
  | .resume _ task | .spawn task _ => task

/-- A spawn's original position breaks ties at equal depth. -/
def precedes (t : Tree) : Candidate → Candidate → Bool
  | .resume .., _ => true
  | .spawn .., .resume .. => false
  | .spawn x i, .spawn y j =>
    decide ((t.ancestors x).length > (t.ancestors y).length ∨
      ((t.ancestors x).length = (t.ancestors y).length ∧ i ≤ j))

def queue (t : Tree) (resuming : List (Nat × Nat)) (spawned : List Nat) : List Candidate :=
  resuming.map (fun (id, task) => .resume id task) ++
    (spawned.zipIdx.map (fun (id, i) => Candidate.spawn id i)).mergeSort (precedes t)

/-- Recompute the Rust slot counter from the current holders. -/
def used (t : Tree) (holding : List Nat) (owner : Nat) : Nat :=
  holding.countP fun task => (t.ancestors task).contains owner

def fits (t : Tree) (holding : List Nat) (c : Candidate) : Bool :=
  (t.ancestors c.holder).all fun a => used t holding a < t.limit a

/-- Scan resumptions first. Each accepted holder counts against every
    later candidate, including the spawns in the second pass. -/
def scan (t : Tree) (holding : List Nat) : List Candidate → List Candidate
  | [] => []
  | c :: cs =>
    if fits t holding c then c :: scan t (c.holder :: holding) cs
    else scan t holding cs

def plan (t : Tree) (holding : List Nat) (resuming : List (Nat × Nat))
    (spawned : List Nat) : List Candidate :=
  scan t holding (queue t resuming spawned)

private theorem scan_sublist (t : Tree) (holding : List Nat) (cs : List Candidate) :
    (scan t holding cs).Sublist cs := by
  induction cs generalizing holding with
  | nil => exact .refl _
  | cons c cs ih =>
    rw [scan]
    split
    · exact .cons_cons c (ih _)
    · exact .cons c (ih _)

/-- Admitted resumptions stay in queue order. No spawn precedes a
    resumption, and deeper spawns come first with ties in spawn order. -/
theorem plan_order (t : Tree) (holding : List Nat) (rs : List (Nat × Nat)) (ss : List Nat) :
    (plan t holding rs ss).Sublist (queue t rs ss) ∧
    (plan t holding rs ss).Pairwise (fun a b => precedes t a b = true) := by
  have sub := scan_sublist t holding (queue t rs ss)
  refine ⟨sub, List.Pairwise.sublist sub ?_⟩
  unfold queue
  rw [List.pairwise_append]
  refine ⟨?_, List.pairwise_mergeSort ?_ ?_ _, ?_⟩
  · rw [List.pairwise_map]
    exact List.pairwise_of_forall (by simp [precedes])
  · intro a b c
    cases a <;> cases b <;> cases c <;> simp [precedes] <;> omega
  · intro a b
    cases a <;> cases b <;> simp [precedes] <;> omega
  · intro a ha b _
    obtain ⟨⟨id, task⟩, _, rfl⟩ := List.mem_map.mp ha
    rfl

private theorem scan_bound (t : Tree) (holding : List Nat) (cs : List Candidate) (a : Nat) :
    used t holding a + used t ((scan t holding cs).map Candidate.holder) a ≤
      max (used t holding a) (t.limit a) := by
  induction cs generalizing holding with
  | nil => simp [scan, used, Nat.le_max_left]
  | cons c cs ih =>
    rw [scan]
    split
    · rename_i ok
      have next := ih (c.holder :: holding)
      have room : a ∈ t.ancestors c.holder → used t holding a < t.limit a :=
        fun ha => of_decide_eq_true (List.all_eq_true.mp ok a ha)
      simp only [List.map_cons, used, List.countP_cons, List.contains_iff_mem] at next room ⊢
      by_cases ha : a ∈ t.ancestors c.holder <;> simp [ha] at next room ⊢ <;> omega
    · exact ih holding

/-- Every ancestor stays within its limit if it started there. If its
    limit was lowered below its current usage, it takes no new holders. -/
theorem plan_bound (t : Tree) (holding : List Nat) (rs : List (Nat × Nat)) (ss : List Nat)
    (a : Nat) :
    used t (holding ++ (plan t holding rs ss).map Candidate.holder) a ≤
      max (used t holding a) (t.limit a) := by
  unfold used
  rw [List.countP_append]
  exact scan_bound t holding (queue t rs ss) a

/-- No candidate left in either queue could still fit at the end of this
    pass. In particular a blocked candidate cannot stop the scan early. -/
theorem skipped_blocked (t : Tree) (holding : List Nat) (cs : List Candidate)
    (c : Candidate) (waiting : c ∈ cs) (skipped : c ∉ scan t holding cs) :
    ∃ a ∈ t.ancestors c.holder,
      t.limit a ≤ used t holding a + used t ((scan t holding cs).map Candidate.holder) a := by
  induction cs generalizing holding with
  | nil => contradiction
  | cons head tail ih =>
    rw [scan] at skipped ⊢
    by_cases ok : fits t holding head = true
    · rw [ite_eq_left ok] at skipped ⊢
      simp only [List.mem_cons, not_or] at skipped
      obtain ⟨ne, skip⟩ := skipped
      obtain ⟨a, anc, full⟩ := ih _ ((List.mem_cons.mp waiting).resolve_left ne) skip
      refine ⟨a, anc, ?_⟩
      simp only [List.map_cons, used, List.countP_cons] at full ⊢
      omega
    · rw [ite_eq_right ok] at skipped ⊢
      rcases List.mem_cons.mp waiting with rfl | later
      · obtain ⟨a, anc, full⟩ := List.all_eq_false.mp (Bool.eq_false_iff.mpr ok)
        have atLimit : t.limit a ≤ used t holding a := Nat.le_of_not_lt
          (fun lt => full (decide_eq_true lt))
        exact ⟨a, anc, Nat.le_add_right_of_le atLimit⟩
      · exact ih _ later skipped

end Runvil.Admission
