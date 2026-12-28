import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.admission.Parents

/-! Slot-counter refinement for Admission::plan, count_slot and can_admit.
    The Rust bodies are guarded by extract_spawn_queue.py. Sparse.lean connects
    the extracted table operations to these indexed reads. The model checks every increment against
    a supplied machine maximum. Allocation succeeds and the arena is fixed
    for a pass. Ranking and candidate order come from Admission.queue. -/
namespace Runvil.Admission.Counters

abbrev Counts := Nat → Nat

def inc (c : Counts) (i : Nat) : Counts := fun a => if a = i then c a + 1 else c a

def charge (size top : Nat) : List Nat → Counts → Option Counts
  | [], c => some c
  | i :: rest, c =>
      if i < size ∧ c i < top then charge size top rest (inc c i) else none

def initial (t : Tree) (size top : Nat) : List Nat → Counts → Option Counts
  | [], c => some c
  | i :: rest, c => do
    let next ← charge size top (t.ancestors i) c
    initial t size top rest next

/-- An unchecked Rust access would fall outside the model. A selected
    candidate with inconsistent task metadata returns a planning failure
    before any queue can be modified. -/
inductive Result where
  | invalid (who : Candidate)
  | admitted (ids : List Candidate) (counters : Counts)

def prepend (c : Candidate) : Result → Result
  | .invalid who => .invalid who
  | .admitted ids counts => .admitted (c :: ids) counts

def check (legal : Candidate → Bool) (t : Tree) (size top : Nat) :
    List Candidate → Counts → Option Result
  | [], c => some (.admitted [] c)
  | x :: xs, c => do
    let path := t.ancestors x.holder
    if !path.all (· < size) then none
    else if !path.all (fun a => c a < t.limit a) then check legal t size top xs c
    else if !legal x then some (.invalid x)
    else
      let next ← charge size top path c
      prepend x <$> check legal t size top xs next

def WithinArena (t : Tree) (size : Nat) : Prop :=
  ∀ i, i < size → (t.ancestors i).Nodup ∧ ∀ a ∈ t.ancestors i, a < size

/-- The existing earlier-parent invariant suffices for distinct, in-bounds
    counter accesses across the full u32 domain of chain indices. -/
theorem addresses (a : Arena) (order : Earlier a) (size : Nat) (small : size ≤ 2^32) :
    WithinArena (asTree a order) size := by
  intro i valid
  have rep : (UInt32.ofNat i).toNat = i := by
    rw [UInt32.toNat_ofNat', Nat.mod_eq_of_lt (by omega)]
  have strict := List.pairwise_cons.mp (path_strict a order (UInt32.ofNat i))
  constructor
  · rw [asTree, List.Nodup, List.pairwise_map]
    exact strict.2.imp fun h eq => by omega
  · intro j mem
    obtain ⟨p, hp, rfl⟩ := List.mem_map.mp mem
    have := strict.1 p hp
    omega

private theorem charged (size top : Nat) (path : List Nat) (c : Counts)
    (distinct : path.Nodup) (safe : ∀ i ∈ path, i < size ∧ c i < top) :
    charge size top path c = some (fun a => if a ∈ path then c a + 1 else c a) := by
  induction path generalizing c with
  | nil => simp [charge]
  | cons i xs ih =>
    obtain ⟨fresh, rest⟩ := List.nodup_cons.mp distinct
    rw [charge, ite_eq_left (safe i (by simp)), ih _ rest]
    · congr 1
      funext a
      by_cases same : a = i
      · subst a; simp [inc, fresh]
      · simp [inc, same]
    · intro j mem
      have diff : j ≠ i := by rintro rfl; contradiction
      simpa [inc, diff] using safe j (by simp [mem])

variable (t : Tree) (size top : Nat) (arena : WithinArena t size)

private theorem add (held : List Nat) (i : Nat) (valid : i < size)
    (room : ∀ a ∈ t.ancestors i, used t held a < top)
    (address : WithinArena t size) :
    charge size top (t.ancestors i) (used t held) = some (used t (i :: held)) := by
  obtain ⟨distinct, safe⟩ := address i valid
  rw [charged size top _ _ distinct (fun a ha => ⟨safe a ha, room a ha⟩)]
  congr 1
  funext a
  simp only [used, List.countP_cons, List.contains_iff_mem]
  split <;> simp_all

include arena

private theorem beginPass (xs held : List Nat) (valid : ∀ i ∈ xs, i < size)
    (room : held.length + xs.length ≤ top) :
    initial t size top xs (used t held) = some (used t (held ++ xs)) := by
  induction xs generalizing held with
  | nil => simp [initial]
  | cons i xs ih =>
    simp only [List.length_cons] at room
    have space : ∀ a ∈ t.ancestors i, used t held a < top := by
      intro a _
      exact Nat.lt_of_le_of_lt List.countP_le_length (by omega)
    have equal : used t ((i :: held) ++ xs) = used t (held ++ i :: xs) := by
      funext a
      simp only [used, List.countP_append, List.countP_cons]
      split <;> omega
    rw [initial, add t size top held i (valid i (by simp)) space arena]
    simp only [bind, Option.bind]
    rw [ih (i :: held) (fun j hj => valid j (by simp [hj])) (by simp; omega), equal]

omit arena in
private theorem empty_count : used t [] = fun _ => 0 := by funext a; simp [used]

/-- Start the counting pass with just arena length and the size of the
    holder set as bounds, including when a limit was lowered. -/
theorem initial_exact (xs : List Nat) (valid : ∀ i ∈ xs, i < size)
    (room : xs.length ≤ top) :
    initial t size top xs (fun _ => 0) = some (used t xs) := by
  simpa [empty_count t] using beginPass t size top arena xs [] valid (by simpa)

omit arena in
def outcome (legal : Candidate → Bool) (t : Tree) (held : List Nat) (ids : List Candidate) :=
  match ids.find? (fun x => !legal x) with
  | some x => Result.invalid x
  | none => Result.admitted ids (used t (held ++ ids.map Candidate.holder))

/-- Ineligible tasks do not cause a metadata error while blocked. All
    increments for accepted tasks fit. A failed pass exposes no partial
    plan. A successful pass agrees with recomputing usage from scratch. -/
theorem agrees (legal : Candidate → Bool) (held : List Nat) (xs : List Candidate)
    (valid : ∀ x ∈ xs, x.holder < size) (limit : ∀ a < size, t.limit a ≤ top) :
    check legal t size top xs (used t held) = some (outcome legal t held (scan t held xs)) := by
  induction xs generalizing held with
  | nil => simp [check, scan, outcome]
  | cons x xs ih =>
    have limits := arena x.holder (valid x (by simp))
    have inside : (t.ancestors x.holder).all (· < size) = true :=
      List.all_eq_true.mpr fun i hi => decide_eq_true (limits.2 i hi)
    have rest := ih (valid := fun y mem => valid y (by simp [mem]))
    rw [check, scan]
    simp only [inside, Bool.not_true, Bool.false_eq_true, ↓reduceIte]
    by_cases ok : fits t held x = true
    · rw [ite_eq_left ok]
      have room : ∀ i ∈ t.ancestors x.holder, used t held i < top :=
        fun i hi => Nat.lt_of_lt_of_le (of_decide_eq_true (List.all_eq_true.mp ok i hi))
          (limit i (limits.2 i hi))
      unfold fits at ok
      simp only [ok, Bool.not_true, Bool.false_eq_true, ↓reduceIte]
      cases h : legal x with
      | false => simp [h, outcome]
      | true =>
        rw [add t size top held x.holder (valid x (by simp)) room arena]
        have same (ys : List Nat) : used t ((x.holder :: held) ++ ys) =
            used t (held ++ x.holder :: ys) := by
          funext a
          simp only [used, List.countP_append, List.countP_cons]
          split <;> omega
        simp only [bind, Option.bind, rest, outcome, List.find?_cons, h, Bool.not_true,
          Bool.false_eq_true, ↓reduceIte, List.map_cons, same]
        cases (scan t (x.holder :: held) xs).find? (fun x => !legal x) <;> rfl
    · rw [ite_eq_right ok]
      have fail := Bool.eq_false_iff.mpr ok
      unfold fits at fail
      simp only [fail, Bool.not_false, ↓reduceIte]
      exact rest held

end Runvil.Admission.Counters
