import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.TeardownJoins
import Runvil.«crates-engine».«runvil-vfs».src.handle.scope.ClockView

/-! Scope clock effects of the serialized teardown pass up to handle
    removal. Access IDs are stable. The handle either upgrades or has
    expired. Assume representable increments, successful locks and no
    intervening scope updates. Sharing is allowed to change at each call. -/
namespace Runvil.Teardown.Clocks
open ClockView Joins

def Valid (m : Table) : Prop := ∀ i v, m i = some v → v.id = i ∧ sound v

def Grows (m n : Table) : Prop :=
  ∀ i v, m i = some v → ∃ w, n i = some w ∧ ∀ k, read v k ≤ read w k

structure Policy where
  active : Call → Bool
  shared : Table → Call → Bool
  same : ∀ m p o c, m p.access.toNat = some o → m p.child.toNat = some c →
    shared m p → o.seen = c.seen

def applyCall (h : Policy) (m : Table) (p : Call) : Table :=
  (ClockView.join (h.active p) (h.shared m p) m p.access.toNat p.child.toNat).table

def run (h : Policy) (m : Table) (xs : List Call) := xs.foldl (applyCall h) m

private theorem reflG (m : Table) : Grows m m :=
  fun _ v atV => ⟨v, atV, fun _ => Nat.le_refl _⟩

private theorem transG {a b c : Table} (ab : Grows a b) (bc : Grows b c) : Grows a c := by
  intro i v atV
  obtain ⟨w, atW, vw⟩ := ab i v atV
  obtain ⟨u, atU, wu⟩ := bc i w atW
  exact ⟨u, atU, fun k => Nat.le_trans (vw k) (wu k)⟩

private theorem distinct (h : Policy) (m : Table) (p : Call) (valid : Valid m)
    (up : h.active p = true) (o c : View) (owner : m p.access.toNat = some o)
    (child : m p.child.toNat = some c) (ne : p.access.toNat ≠ p.child.toNat) :
    Valid (applyCall h m p) ∧ Grows m (applyCall h m p) ∧
    ∃ w, applyCall h m p p.access.toNat = some w ∧
      ∀ k, k ≠ p.access.toNat → read c k ≤ read w k := by
  obtain ⟨oi, os⟩ := valid _ _ owner
  obtain ⟨ci, cs⟩ := valid _ _ child
  have diff : o.id ≠ c.id := by rw [oi, ci]; exact ne
  have same := h.same m p o c owner child
  let shared := h.shared m p
  let next := applyCall h m p
  have changed : next p.access.toNat = some (merge o c shared) := by
    simp [next, applyCall, ClockView.join, up, ne, owner, child, shared]
  have moved : next p.child.toNat = some { c with own := c.own + 1 } := by
    simp [next, applyCall, ClockView.join, up, ne, Ne.symm ne, owner, child]
  have frame (i : Nat) (a : i ≠ p.access.toNat) (b : i ≠ p.child.toNat) : next i = m i := by
    simp [next, applyCall, ClockView.join, up, ne, owner, child, a, b]
  unfold next at changed moved frame
  have maximum := joined o c shared same cs diff
  refine ⟨?_, ?_, merge o c shared, changed, ?_⟩
  · intro i w got
    by_cases a : i = p.access.toNat
    · subst i
      rw [changed] at got
      cases got
      simp [merge, sound, oi, ci, ne] at os ⊢
      exact os
    by_cases b : i = p.child.toNat
    · subst i
      rw [moved] at got
      cases got
      exact ⟨ci, Nat.le_succ_of_le cs.1, Nat.le_succ_of_le cs.2⟩
    rw [frame i a b] at got
    exact valid i w got
  · intro i v got
    by_cases a : i = p.access.toNat
    · subst i
      rw [owner] at got
      cases got
      refine ⟨_, changed, ?_⟩
      intro k
      by_cases eq : k = o.id
      · subst k
        rw [owner_unchanged]
        simp [ClockView.read]
      rw [maximum k eq]
      exact Nat.le_max_left ..
    by_cases b : i = p.child.toNat
    · subst i
      rw [child] at got
      cases got
      refine ⟨_, moved, ?_⟩
      intro k
      by_cases eq : k = c.id <;> simp [ClockView.read, eq]
    exact ⟨v, (frame i a b).trans got, fun _ => Nat.le_refl _⟩
  · intro k other
    rw [maximum k (by rwa [oi])]
    exact Nat.le_max_right ..

private theorem single (h : Policy) (m : Table) (p : Call) (valid : Valid m) :
    Valid (applyCall h m p) ∧ Grows m (applyCall h m p) := by
  by_cases skip : h.active p = false ∨ p.access.toNat = p.child.toNat ∨
      m p.access.toNat = none ∨ m p.child.toNat = none
  · unfold applyCall
    rw [skipped _ _ _ _ _ skip]
    exact ⟨valid, reflG m⟩
  simp only [not_or, Bool.not_eq_false, Option.ne_none_iff_exists'] at skip
  obtain ⟨up, ne, ⟨o, owner⟩, c, child⟩ := skip
  obtain ⟨preserved, grows, _⟩ := distinct h m p valid up o c owner child ne
  exact ⟨preserved, grows⟩

theorem monotone (h : Policy) (m : Table) (ps : List Call) (valid : Valid m) :
    Valid (run h m ps) ∧ Grows m (run h m ps) := by
  induction ps generalizing m with
  | nil => exact ⟨valid, reflG m⟩
  | cons p ps ih =>
    obtain ⟨preserved, grows⟩ := single h m p valid
    obtain ⟨ready, more⟩ := ih _ preserved
    exact ⟨ready, transG grows more⟩

/-- Each applicable task's initial observations survive the entire
    serialized pass, including any subsequent join on either identity.
    This is direct ownership, without assuming children are joined
    before parents. -/
theorem retained (h : Policy) (m : Table) (valid : Valid m)
    (entries : List Tasks.TaskEntry) (chains : Chains UInt64)
    (p : Call) (up : h.active p = true)
    (access : ∃ chain, chains[p.owner]? = some chain ∧ chain.access = some p.access)
    (owned : ∃ e ∈ entries, e.owner.toNat = p.owner ∧ ∃ j, e.backing = .Chain j p.child)
    (o c : View) (owner : m p.access.toNat = some o) (child : m p.child.toNat = some c)
    (ne : p.access.toNat ≠ p.child.toNat) :
    ∃ w, run h m (calls true entries chains) p.access.toNat = some w ∧
      ∀ k, k ≠ p.access.toNat → read c k ≤ read w k := by
  have hit := (exact_calls true entries chains p).mpr ⟨rfl, access, owned⟩
  obtain ⟨before, after, shape⟩ := List.append_of_mem hit
  obtain ⟨prior, growth⟩ := monotone h m before valid
  obtain ⟨o', older, _⟩ := growth _ _ owner
  obtain ⟨c', current, seen⟩ := growth _ _ child
  obtain ⟨now, _, w, joinedAt, learned⟩ :=
    distinct h _ p prior up o' c' older current ne
  obtain ⟨_, continued⟩ := monotone h _ after now
  obtain ⟨final, finalAt, kept⟩ := continued _ w joinedAt
  rw [shape, run, List.foldl_append, List.foldl_cons]
  exact ⟨final, finalAt, fun k other =>
    Nat.le_trans (seen k) (Nat.le_trans (learned k other) (kept k))⟩

end Runvil.Teardown.Clocks
