import Runvil.«crates-engine».«runvil-lua».src.projection.Pairing

/-! Compose accepted segments of the projection loop. A segment begins at
    a non-tool record and includes all following tool records up to the
    next non-tool record. Non-calling records and the start of the list
    have an empty declaration slice, so orphans still fail. As in Pairing,
    assume parsed fields and a legal leading system block. -/
namespace Runvil.Pairing.Conversation

structure Segment where
  calls : List Nat
  results : List Nat

/-- The per-reply writes left behind after a segment succeeds. -/
def finish (m : Index) : List Nat → Index
  | [] => m
  | k :: ks => finish (set m k false) ks

def accepted : Index → List Segment → Prop
  | _, [] => True
  | m, s :: rest => ∃ opened, declare m s.calls = some opened ∧
      (replies s.calls opened s.results).1 = .accept ∧
      accepted (finish opened s.results) rest

private theorem written (m : Index) (results : List Nat) (k : Nat) :
    finish m results k = if k ∈ results then some false else m k := by
  induction results generalizing m with
  | nil => simp [finish]
  | cons x xs ih =>
    rw [finish, ih]
    by_cases eq : k = x <;> simp [set, eq]

/-- A successful exchange closes every new key. Every earlier key survives,
    so later calls cannot reuse it. -/
theorem retained {prev opened : Index} {s : Segment}
    (closed : ∀ k, prev k ≠ some true)
    (dec : declare prev s.calls = some opened)
    (ok : (replies s.calls opened s.results).1 = .accept) (k : Nat) :
    finish opened s.results k = if k ∈ s.calls then some false else prev k := by
  have eq := ((exactly_once prev opened s.calls s.results closed dec).mp ok).2 k
  rw [written, index_keys dec]
  by_cases hk : k ∈ s.calls <;> simp [eq, hk]

private theorem characterize (m : Index) (segs : List Segment)
    (closed : ∀ k, m k ≠ some true) :
    accepted m segs ↔ (segs.flatMap Segment.calls).Nodup ∧
      (∀ k ∈ segs.flatMap Segment.calls, m k = none) ∧
      ∀ s ∈ segs, s.results.Perm s.calls := by
  induction segs generalizing m with
  | nil => simp [accepted]
  | cons s rest ih =>
    rw [accepted, List.flatMap_cons, List.nodup_append, List.forall_mem_cons]
    constructor
    · rintro ⟨opened, dec, ok, tail⟩
      have h := retained (s := s) closed dec ok
      have good := (valid_declaration m s.calls).mp (by simp [dec])
      have paired := (exactly_once m opened _ _ closed dec).mp ok
      have matched := (List.perm_ext_iff_of_nodup paired.1 good.1).mpr paired.2
      have done : ∀ k, finish opened s.results k ≠ some true := by
        intro k
        rw [h]
        split <;> simp [closed]
      obtain ⟨unique, unused, aligned⟩ := (ih _ done).mp tail
      simp only [h] at unused
      refine ⟨⟨good.1, unique, ?_⟩, ?_, matched, aligned⟩
      · rintro a ha _ hb rfl
        simpa [ha] using unused a hb
      · intro k hk
        rcases List.mem_append.mp hk with h₁ | h₂
        · exact good.2 k h₁
        · specialize unused k h₂
          split at unused <;> simp_all
    · rintro ⟨⟨unique, uniqueTail, disjoint⟩, unused, matched, aligned⟩
      have declared := (valid_declaration m s.calls).mpr
        ⟨unique, fun k hk => unused k (List.mem_append_left _ hk)⟩
      cases dec : declare m s.calls with
      | none => simp [dec] at declared
      | some opened =>
        have ok := (exactly_once m opened s.calls s.results closed dec).mpr
          ⟨matched.symm.nodup unique, fun _ => matched.mem_iff⟩
        have h := retained (s := s) closed dec ok
        have done : ∀ k, finish opened s.results k ≠ some true := by
          intro k
          rw [h]
          split <;> simp [closed]
        refine ⟨opened, rfl, ok, (ih _ done).mpr ⟨uniqueTail, ?_, aligned⟩⟩
        intro k hk
        have absent : k ∉ s.calls := fun h' => disjoint k h' k hk rfl
        simpa [h, absent] using unused k (List.mem_append_right _ hk)

theorem valid_iff (segs : List Segment) :
    accepted (fun _ => none) segs ↔ (segs.flatMap Segment.calls).Nodup ∧
      ∀ s ∈ segs, s.results.Perm s.calls := by
  simpa using characterize (fun _ => none) segs (by simp)

end Runvil.Pairing.Conversation
