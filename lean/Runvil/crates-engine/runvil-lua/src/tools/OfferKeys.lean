import Runvil.«crates-engine».«runvil-lua».src.vm.CatalogPacks
import Runvil.«crates-engine».«runvil-lua».src.bindings.Counts

/-! Each ID is the canonical Display output of a successfully visited tool.
    At a refusal, take just the successful prefix. Assume no concurrent map
    mutation. Clearing a Rust String keeps capacity and writing a string
    fitting that capacity needs no growth. We count rows that could grow
    the buffer, not allocator calls within one formatting operation. -/

namespace Runvil.OfferKeys

open CatalogPacks Counts

/-- Track the actions visible to one key, and the number of rows exceeding
    the maximum number of bytes previously held by the shared buffer. -/
def visit (key previous : String) (high : Nat) : List String → List Action × Nat
  | [] => ([], 0)
  | id :: ids =>
    let current := writeKey previous id
    let rest := visit key current (max high current.utf8ByteSize) ids
    (if current = key then .ensure :: rest.1 else rest.1,
      (if high < current.utf8ByteSize then 1 else 0) + rest.2)

private theorem fresh (previous id : String) : writeKey previous id = id := by
  simp [writeKey]
  rfl

private theorem no_increment (n : Nat) :
    (List.replicate n Action.ensure).count .increment = 0 := by
  rw [List.count_eq_zero]
  simp

private theorem actions (key previous : String) (high : Nat) (ids : List String) :
    (visit key previous high ids).1 = List.replicate (ids.count key) .ensure := by
  induction ids generalizing previous high with
  | nil => rfl
  | cons id ids ih =>
    by_cases h : id = key <;> simp [visit, fresh, ih, h, List.replicate_succ]

/-- Across direct and Pack visits, an existing counter survives, with
    no new owned key, even if a shorter identifier follows a longer one. -/
theorem existing (key : String) (ids : List String) (n : Nat) (fits : n < 2^64) :
    run (some n) (visit key "" 0 ids).1 = some (some n, 0) := by
  rw [actions]
  have h : (List.replicate (ids.count key) Action.ensure).count .increment = 0 := no_increment _
  simpa [h] using seeded (List.replicate (ids.count key) Action.ensure) n (by simpa [h])

/-- A new counter requires one retained key exactly when visited. -/
theorem new_key (key : String) (ids : List String) :
    run none (visit key "" 0 ids).1 =
      if key ∈ ids then some (some 0, 1) else some (none, 0) := by
  rw [actions]
  by_cases h : key ∈ ids
  · rw [ite_eq_left h]
    have pos := List.count_pos_iff.mpr h
    cases eq : ids.count key with
    | zero => omega
    | succ n =>
      rw [List.replicate_succ]
      simpa [no_increment] using first_use Action.ensure (List.replicate n Action.ensure) (by simp [no_increment])
  · rw [List.count_eq_zero.mpr h, ite_eq_right h]
    rfl

/-- Only a new byte-length record can require buffer growth. In particular
    a prefix reaching the longest key rules out growth in the entire suffix. -/
theorem growth (key previous : String) (high bound : Nat) (ids : List String)
    (bounded : ∀ id ∈ ids, id.utf8ByteSize ≤ bound) :
    (visit key previous high ids).2 ≤ bound - high := by
  induction ids generalizing previous high with
  | nil => simp [visit]
  | cons id ids ih =>
    have limit := bounded id (by simp)
    have rest := ih id (max high id.utf8ByteSize) (fun k hk => bounded k (by simp [hk]))
    simp only [visit, fresh]
    split <;> omega

end Runvil.OfferKeys
