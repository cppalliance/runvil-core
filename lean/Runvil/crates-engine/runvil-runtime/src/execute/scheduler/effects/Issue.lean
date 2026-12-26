import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Arrive

/-! Allocation and numbering in the extracted effect table. Only the
    non-overflowing case is common to checked and wrapping Rust builds. -/
namespace Runvil.Extracted

variable {A P E I Map O : Type}

private theorem next_exact (n : UInt64) (space : n.toNat + 1 < 2^64) :
    (n + 1).toNat = n.toNat + 1 := by
  rw [UInt64.toNat_add]
  exact Nat.mod_eq_of_lt space

theorem issue_exact (t : EffectTable (Entries A) (Issued P E))
    (c : UInt32) (p : P) (e : E) (r : Continuation A)
    (space : t.next_effect.toNat + 1 < 2^64) :
    t.issue c p e r = .ok (t.next_effect, { t with
      outstanding := t.outstanding.insert t.next_effect (some ⟨c, r⟩)
      issued := t.issued.push ⟨t.next_effect, p, e⟩
      next_effect := t.next_effect + 1 }) ∧
    (t.next_effect + 1).toNat = t.next_effect.toNat + 1 := by
  refine ⟨?_, next_exact _ space⟩
  unfold EffectTable.issue Lib.increment
  rw [ite_eq_left space]
  rfl

/-- A run starting from the empty model cannot replace a live entry,
    even after arbitrary withdrawals and answers. -/
theorem issue_refines (t : EffectTable (Entries A) (Issued P E))
    (c : UInt32) (p : P) (e : E) (r : Continuation A)
    (history : List Action) (s : Table) (reached : s = Table.run {} history)
    (agree : Agrees (fun m i => m[i]?) t.outstanding s)
    (counter : t.next_effect.toNat = s.nextId)
    (space : s.nextId + 1 < 2^64) :
    t.outstanding[t.next_effect]? = none ∧
    ∃ t', t.issue c p e r = .ok (t.next_effect, t') ∧
      t'.next_effect.toNat = (s.advance .issue).nextId ∧
      Agrees (fun m i => m[i]?) t'.outstanding (s.advance .issue) := by
  have free : s.nextId ∉ s.outstanding := reached ▸ Table.fresh history
  have old := agree t.next_effect
  simp only [Table.arrival, counter, ite_eq_right free] at old
  constructor
  · cases h : t.outstanding[t.next_effect]? with
    | none => rfl
    | some x => cases x <;> simp [h, classify] at old
  obtain ⟨issued, inc⟩ := issue_exact t c p e r (by rwa [counter])
  refine ⟨_, issued, inc.trans (by simp [Table.advance, counter]), ?_⟩
  intro j
  simp only [Std.HashMap.getElem?_insert]
  by_cases eq : j = t.next_effect
  · subst j
    simp [classify, Table.advance, Table.arrival, counter]
  · have ne : j.toNat ≠ s.nextId := by
      rw [← counter]
      exact fun h => eq (UInt64.toNat_inj.mp h)
    have atJ := agree j
    simp [Ne.symm eq, Table.advance, Table.arrival, ne] at atJ ⊢
    exact atJ

theorem round_exact (t : EffectTable Map I) (origin : O)
    (space : t.next_round.toNat + 1 < 2^64) :
    t.number_round origin = .ok (⟨t.next_round, origin⟩,
      { t with next_round := t.next_round + 1 }) ∧
    (t.next_round + 1).toNat = t.next_round.toNat + 1 := by
  refine ⟨?_, next_exact _ space⟩
  unfold EffectTable.number_round Lib.increment
  rw [ite_eq_left space]
  rfl

/-- The checked interpretation has no successor at the boundary. In
    wrapping arithmetic the same increment reuses zero. -/
theorem counter_boundary :
    Lib.increment 18446744073709551615 = .error () ∧
    (18446744073709551615 : UInt64) + 1 = 0 := ⟨rfl, rfl⟩

end Runvil.Extracted
