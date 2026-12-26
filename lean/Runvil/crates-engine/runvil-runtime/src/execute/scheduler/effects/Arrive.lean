import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Model
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Extracted
import Std.Data.HashMap.Lemmas

namespace Runvil.Extracted

variable {Map Pending IssuedEffect Error : Type}

abbrev Lookup (Map Pending : Type) := Map → UInt64 → Option (Option Pending)

/-- The only assumption about std::collections::HashMap. Removal succeeds,
    returns the previous entry and clears exactly the requested key. -/
def Removes (lookup : Lookup Map Pending) (remove : Remove Map Pending Error) : Prop :=
  ∀ m i, ∃ m', remove m i = .ok (lookup m i, m') ∧
    ∀ j, lookup m' j = if j = i then none else lookup m j

/-- A concrete witness for the contract using Lean's standard map. -/
theorem hashMap_removes (P : Type) :
    Removes (fun (m : Std.HashMap UInt64 (Option P)) i => m[i]?)
      (fun m i => Except.ok (ε := Empty) (m[i]?, m.erase i)) := by
  intro m i
  refine ⟨m.erase i, rfl, ?_⟩
  intro j
  change (m.erase i)[j]? = if j = i then none else m[j]?
  rw [Std.HashMap.getElem?_erase]
  by_cases h : i = j
  · subst j
    simp
  · simp [h, Ne.symm h]

/-- Keep the actual payload so returning a different continuation would fail. -/
def Arrival.entry : Arrival Pending → Option (Option Pending)
  | .Unknown => none
  | .Orphaned => some none
  | .Awaited p => some (some p)

def classify : Option (Option Pending) → Runvil.Arrival
  | none => .unknown
  | some none => .orphaned
  | some (some _) => .awaited

/-- Compare every representable effect ID with the public observations of
    the abstract table. The other Rust fields must survive verbatim. -/
def Agrees (lookup : Lookup Map Pending) (m : Map) (s : Table) : Prop :=
  ∀ i, classify (lookup m i) = s.arrival i.toNat

theorem arrive_refines (lookup : Lookup Map Pending) (remove : Remove Map Pending Error)
    (contract : Removes lookup remove) (t : EffectTable Map IssuedEffect)
    (s : Table) (consistent : Agrees lookup t.outstanding s) (i : UInt64) :
    ∃ answer m',
      t.arrive remove i = .ok (answer, { t with outstanding := m' }) ∧
      answer.entry = lookup t.outstanding i ∧
      classify answer.entry = s.arrival i.toNat ∧
      (∀ j, lookup m' j = if j = i then none else lookup t.outstanding j) ∧
      Agrees lookup m' (s.advance (.arrive i.toNat)) := by
  obtain ⟨m', call, keys⟩ := contract t.outstanding i
  have after : Agrees lookup m' (s.advance (.arrive i.toNat)) := by
    intro j
    rw [keys]
    by_cases eq : j = i
    · subst j
      simp [classify, Table.advance, Table.arrival]
    · have ne : j.toNat ≠ i.toNat := fun h => eq (UInt64.toNat_inj.mp h)
      simp [eq, consistent j, Table.advance, Table.arrival, ne]
  have before := consistent i
  unfold EffectTable.arrive
  rw [call]
  cases h : lookup t.outstanding i with
  | none =>
    rw [h] at before
    exact ⟨.Unknown, m', rfl, rfl, before, keys, after⟩
  | some entry =>
    rw [h] at before
    cases entry with
    | none => exact ⟨.Orphaned, m', rfl, rfl, before, keys, after⟩
    | some p => exact ⟨.Awaited p, m', rfl, rfl, before, keys, after⟩

end Runvil.Extracted
