import Runvil.«crates-engine».«runvil-vfs».src.handle.claims.Retention

/-!
One pattern bucket, after dead-scope removal. On any overlapping write the
ledger visits the whole bucket. A later glob overwrites one reader by ExecId,
and death removes a whole scope. Other writes do not clear pattern readers.
Model intervening overwrites by their last values and let the caller remove
whole scopes. Compare the new pattern pass with omitting just that pass,
holding the other buckets and later liveness observations fixed. A second
compaction can apply the same argument anew.
-/

namespace Runvil.Claims.PatternReaders
open Conflicts Retention

def Earlier (a b : Candidate) : Prop :=
  a.scope = b.scope ∧ a.ordinal ≤ b.ordinal

private theorem self (a : Candidate) : Earlier a a := ⟨rfl, UInt64.le_refl _⟩

private theorem trans {a b c : Candidate} (h : Earlier a b) (h' : Earlier b c) : Earlier a c :=
  ⟨h.1.trans h'.1, UInt64.le_trans h.2 h'.2⟩

private theorem step (c : Candidate) (xs : List Candidate) (x : Candidate) (h : x = c ∨ x ∈ xs) :
    ∃ y ∈ keep true c xs, Earlier y x := by
  induction xs with
  | nil =>
    have eq : x = c := by simpa using h
    exact ⟨x, by simp [keep, eq], self x⟩
  | cons a rest ih =>
    rw [keep]
    split
    · rename_i eq
      simp only [beq_iff_eq] at eq
      have m : Earlier (if prefer true c a then c else a) c ∧
          Earlier (if prefer true c a then c else a) a := by
        split
        · rename_i h
          simp [prefer, earlier] at h
          exact ⟨self _, eq.symm, h.elim UInt64.le_of_lt
            (fun h => h.1 ▸ UInt64.le_refl _)⟩
        · rename_i h
          simp [prefer, earlier, UInt64.lt_iff_toNat_lt] at h
          exact ⟨⟨eq, UInt64.le_iff_toNat_le.mpr h.1⟩, self _⟩
      rcases h with rfl | mem
      · exact ⟨_, List.mem_cons_self, m.1⟩
      rcases List.mem_cons.mp mem with rfl | tail
      · exact ⟨_, List.mem_cons_self, m.2⟩
      · exact ⟨x, List.mem_cons_of_mem _ tail, self x⟩
    · by_cases e : x = a
      · exact ⟨x, by simp [e], self x⟩
      obtain ⟨y, mem, ok⟩ := ih (by grind)
      exact ⟨_, List.mem_cons_of_mem _ mem, ok⟩

private theorem least (xs : List Candidate) (x : Candidate) (h : x ∈ xs) :
    ∃ y ∈ winners true xs, Earlier y x := by
  induction xs with
  | nil => simp at h
  | cons a rest ih =>
    rcases List.mem_cons.mp h with e | mem
    · exact step a (winners true rest) x (.inl e)
    obtain ⟨y, present, ok⟩ := ih mem
    obtain ⟨z, chosen, good⟩ := step a (winners true rest) y (.inr present)
    exact ⟨z, chosen, trans good ok⟩

/-- Every reader still has a representative in its own scope of at
most its ordinal. Unordered readers always represent themselves. -/
theorem representative (p : Observed) (xs : List Candidate) (x : Candidate) (h : x ∈ xs) :
    ∃ y ∈ collapse p true xs, Earlier y x := by
  cases e : ordered p x with
  | false => exact ⟨x, (retained true p xs).2.1 x h e, self x⟩
  | true =>
    obtain ⟨y, mem, ok⟩ := least (xs.filter (ordered p)) x (List.mem_filter.mpr ⟨h,e⟩)
    exact ⟨y, List.mem_append_right _ (List.mem_map.mpr ⟨y, mem, rfl⟩), ok⟩

/-- The compacted map has exactly one slot for each unordered epoch
plus one per scope represented in the ordered set. For example, a
single fully ordered scope uses one slot regardless of fan-out. This
does not bound the backing HashMap's spare capacity. -/
theorem slots (p : Observed) (xs : List Candidate) :
    ∃ scopes : List ScopeId, scopes.Nodup ∧
      (∀ sid, sid ∈ scopes ↔ ∃ x ∈ xs, ordered p x = true ∧ x.scope = sid) ∧
      (collapse p true xs).length =
        (xs.filter (fun x => !ordered p x)).length + scopes.length := by
  obtain ⟨unique, _, represents⟩ := per_scope true (xs.filter (ordered p))
  refine ⟨_, unique, ?_, by simp [collapse]⟩
  intro sid
  rw [represents]
  simp only [List.mem_map, List.mem_filter, and_assoc]

attribute [local instance] lexOrd

private def First (p q : ConflictPick) : Prop :=
  (compare p.priority q.priority).isLE

private theorem first {a b : Candidate} (s : Scope) (same : a.scope = b.scope)
    (lt : a.ordinal < b.ordinal) : First (a.pick s) (b.pick s) := by
  have h : compare a.ordinal b.ordinal = .lt := by
    change compareOfLessAndEq _ _ = _
    simp [compareOfLessAndEq, lt]
  change ( (compare (a.scope != s.id) (b.scope != s.id)).then
    ((compare a.ordinal b.ordinal).then
      ((compare a.clock b.clock).then
        (compare (a.kind matches .Write) (b.kind matches .Write))))).isLE
  simp [same, h]

private theorem unique {a b : ConflictPick} (ab : First a b) (ba : First b a) : a = b := by
  have eq : a.priority = b.priority :=
    Std.LawfulEqOrd.eq_of_compare (Std.OrientedCmp.isLE_antisymm ab ba)
  cases a with | mk _ _ _ x =>
    cases b with | mk _ _ _ y =>
      cases x <;> cases y <;> simp_all [ConflictPick.priority]

private theorem equivalent (t : ClaimsTables) (s : Scope) (v : View) (xs ys : List Candidate)
    (sub : ∀ x ∈ ys, x ∈ xs)
    (dominates : ∀ x ∈ xs, x.conflicts t s v →
      ∃ y ∈ ys, y.conflicts t s v ∧ First (y.pick s) (x.pick s))
    (path : String) (kind : ClaimKind) :
    search t s v ys path kind = search t s v xs path kind := by
  cases hx : search t s v xs path kind with
  | ok u => exact (accepted_iff ..).mpr (fun x mem => (accepted_iff ..).mp hx x (sub x mem))
  | error a =>
    obtain ⟨pa, va, ka, ⟨x, mx, bad, xa⟩, minA⟩ := reported_conflict hx
    obtain ⟨z, mz, active, le⟩ := dominates x mx bad
    cases hy : search t s v ys path kind with
    | ok u => exact ((accepted_iff ..).mp hy z mz active).elim
    | error b =>
      obtain ⟨pb, vb, kb, ⟨y, my, hit, yb⟩, minB⟩ := reported_conflict hy
      have eq : b.other = a.other := by
        apply unique
        · rw [← xa]
          exact Std.TransOrd.isLE_trans (minB z mz active) le
        · rw [← yb]
          exact minA y (sub y my) hit
      cases a; cases b
      simp_all

/-- Last inserts by identity, plus old keys not overwritten, followed
by removal of entire scopes. Empty writes and no removals give the
immediate post-prune state. -/
def later (writes : List Candidate) (gone : ScopeId → Bool) (xs : List Candidate) :=
  (writes ++ xs.filter (fun x => !writes.any (fun c => c.identity == x.identity))).filter
    (fun x => !gone x.scope)

private theorem later_mem (writes : List Candidate) (gone : ScopeId → Bool) (xs : List Candidate)
    (x : Candidate) :
    x ∈ later writes gone xs ↔
      (x ∈ writes ∨ (x ∈ xs ∧ ∀ c ∈ writes, c.identity ≠ x.identity)) ∧ gone x.scope = false := by
  simp [later, List.any_eq_false]
  grind

/-- Relative to skipping pattern compaction, an overlapping write gets
the same decision and the same full conflict pick, including clock and
kind, even against competing reads and writes in other buckets.
An ordinal identifies one original epoch per scope in a pattern map.
A later insert for the same ExecId keeps its scope and ordinal. -/
theorem diagnostic (p : Observed) (w : World) (s : Scope) (progress : Progress p w s)
    (v : View) (xs writes other : List Candidate) (gone : ScopeId → Bool)
    (ordinal : ∀ a ∈ xs, ∀ b ∈ xs, a.scope = b.scope → a.ordinal = b.ordinal → a = b)
    (stable : ∀ a ∈ xs, ∀ b ∈ writes, b.identity = a.identity →
      b.scope = a.scope ∧ b.ordinal = a.ordinal)
    (path : String) (kind : ClaimKind) :
    search (ledger w) s v (later writes gone (collapse p true xs) ++ other) path kind =
    search (ledger w) s v (later writes gone xs ++ other) path kind := by
  apply equivalent
  · intro x mem
    simp only [List.mem_append, later_mem] at *
    exact Or.imp_left (And.imp_left (Or.imp_right (And.imp_left (pattern_subset p xs x)))) mem
  intro x mem hit
  by_cases kept : x ∈ later writes gone (collapse p true xs) ++ other
  · exact ⟨x, kept, hit, by simp [First]⟩
  simp only [List.mem_append, later_mem] at mem kept
  obtain ⟨⟨old, unchanged⟩, live⟩ : (x ∈ xs ∧ ∀ c ∈ writes, c.identity ≠ x.identity) ∧
      gone x.scope = false := by grind
  have missing : x ∉ collapse p true xs := by grind
  have seen : ordered p x = true := by
    cases e : ordered p x with
    | true => rfl
    | false => exact (missing ((retained true p xs).2.1 x old e)).elim
  have remote : x.scope ≠ s.id := by
    intro own
    exact (compatible_iff w s v x).mpr (local_order progress x own seen) hit
  obtain ⟨y, present, same, le⟩ := representative p xs x old
  have member := pattern_subset p xs y present
  have lt : y.ordinal < x.ordinal := by
    have ne : y.ordinal ≠ x.ordinal := fun eq => missing (ordinal y member x old same eq ▸ present)
    rw [UInt64.lt_iff_toNat_lt]
    exact Nat.lt_of_le_of_ne (UInt64.le_iff_toNat_le.mp le) (fun h => ne (UInt64.toNat_inj.mp h))
  have winner : ∃ z ∈ later writes gone (collapse p true xs),
      z.scope = x.scope ∧ z.ordinal < x.ordinal := by
    by_cases overwritten : ∃ z ∈ writes, z.identity = y.identity
    · obtain ⟨z, new, eq⟩ := overwritten
      obtain ⟨sc, ord⟩ := stable y member z new eq
      exact ⟨z, (later_mem ..).mpr ⟨.inl new, by rw [sc, same, live]⟩,
        sc.trans same, by rw [ord]; exact lt⟩
    · exact ⟨y, (later_mem ..).mpr ⟨.inr ⟨present, fun z hz eq =>
        overwritten ⟨z, hz, eq⟩⟩, by rw [same, live]⟩, same, lt⟩
  obtain ⟨z, better, scope, low⟩ := winner
  refine ⟨z, List.mem_append_left _ better, ?_, first s scope low⟩
  simpa [Candidate.conflicts, ledger, conflicts, scope, remote] using hit

end Runvil.Claims.PatternReaders
