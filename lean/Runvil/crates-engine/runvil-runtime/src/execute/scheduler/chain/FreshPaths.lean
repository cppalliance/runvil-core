import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.chain.Reservations
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.admission.Growth

/-! A run can alternate child requests and section entries on any chain.
    Model one live counter pair per lineage. Reserve before subsequent
    setup, including when later setup fails or creates only a timer.
    Neither list here is allocated by Rust. They record all successful
    reservations, including those never turned into a task or VM frame. -/
namespace Runvil.Reservations.FreshPaths
open TaskPaths

structure Ledger where
  next : ChainId → UInt32
  issued : List ChainId

def zero : Ledger := ⟨fun _ => 0, []⟩

def take (l : Ledger) (p : ChainId) (after : UInt32) (key : ChainId) : Ledger :=
  ⟨fun q => if q = p then after else l.next q, key :: l.issued⟩

structure Good (l : Ledger) : Prop where
  unique : l.issued.Nodup
  spent : ∀ p i, p ++ [i] ∈ l.issued → i.toNat < (l.next p).toNat
  deep : ∀ key ∈ l.issued, 2 ≤ key.length

private theorem empty : Good zero := by
  constructor <;> simp [zero]

private theorem fresh {l : Ledger} (v : Good l) (p : ChainId) :
    p ++ [l.next p] ∉ l.issued := fun h => Nat.lt_irrefl _ (v.spent _ _ h)

private theorem reserve {l : Ledger} (v : Good l) (p : ChainId) (real : p ≠ [])
    (room : (l.next p).toNat < 2^32 - 1) :
    Good (take l p (l.next p + 1) (p ++ [l.next p])) := by
  have inc : (l.next p + 1).toNat = (l.next p).toNat + 1 := by
    rw [UInt32.toNat_add, UInt32.toNat_one, Nat.mod_eq_of_lt (by omega)]
  refine ⟨List.nodup_cons.mpr ⟨fresh v p, v.unique⟩, ?_, ?_⟩
  · intro q j h
    simp only [take, List.mem_cons] at h ⊢
    rcases h with head | later
    · obtain ⟨rfl, eq⟩ := List.append_inj' head rfl
      cases (List.cons.inj eq).1
      simp [inc]
    · have lt := v.spent q j later
      split
      · subst q; omega
      · exact lt
  · intro key h
    rcases List.mem_cons.mp h with rfl | later
    · have len := List.length_pos_iff.mpr real
      simp only [List.length_append, List.length_singleton]
      omega
    · exact v.deep key later

private theorem nonempty {l : Ledger} (v : Good l) {p : ChainId}
    (known : p ∈ ([0] : ChainId) :: l.issued) : p ≠ [] := by
  rcases List.mem_cons.mp known with rfl | mem
  · simp
  · exact List.length_pos_iff.mp (by have := v.deep _ mem; omega)

def chain (children entries : Ledger) (p : ChainId) : Chain :=
  ⟨p, children.next p, entries.next p⟩

/-- A counter refusal leaves the trace unchanged by child_full and
    entry_full. The actual returned counters are used for every success. -/
inductive History : Ledger → Ledger → Prop where
  | start : History zero zero
  | child {cs es p key c log} : History cs es → p ∈ ([0] : ChainId) :: cs.issued → 4 * (p.length + 1) < 2^63 →
      (chain cs es p).next_child_id [] = some ((.ok key, c), log) →
      History (take cs p c.next_child key) es
  | entry {cs es p text c log key} : History cs es → p ∈ ([0] : ChainId) :: cs.issued →
      (chain cs es p).next_entry_id [] = some ((.ok text, c), log) →
      ReplayKey.parse text = some key →
      History cs (take es p c.next_entry key)

variable {cs es : Ledger}

private theorem issued {p key c log} (fits : 4 * (p.length + 1) < 2^63)
    (call : (chain cs es p).next_child_id [] = some ((.ok key, c), log)) :
    key = p ++ [cs.next p] ∧ c.next_child = cs.next p + 1 ∧ (cs.next p).toNat < 2^32 - 1 := by
  have bound := (cs.next p).toNat_lt
  by_cases room : (cs.next p).toNat < 2^32 - 1
  · rw [child _ _ room fits] at call
    cases call
    exact ⟨rfl, rfl, room⟩
  · have full : (cs.next p).toNat = 2^32 - 1 := by omega
    rw [child_full _ _ full] at call
    cases call

theorem invariant (hist : History cs es) : Good cs ∧ Good es := by
  induction hist with
  | start => exact ⟨empty, empty⟩
  | @child cs es p key c log _ known fits call ih =>
    have real := nonempty ih.1 known
    obtain ⟨keyEq, count, room⟩ := issued fits call
    rw [keyEq, count]
    exact ⟨reserve ih.1 p real room, ih.2⟩
  | @entry cs es p text c log key _ known call parsed ih =>
    have real := nonempty ih.1 known
    have bound := (es.next p).toNat_lt
    by_cases room : (es.next p).toNat < 2^32 - 1
    · obtain ⟨step, decode, _⟩ := entry (chain cs es p) [] room real
      rw [step] at call
      cases call
      rw [decode] at parsed
      cases parsed
      exact ⟨ih.1, reserve ih.2 p real room⟩
    · have full : (es.next p).toNat = 2^32 - 1 := by omega
      rw [entry_full _ _ full] at call
      cases call

/-- No two section entries have the same sys.id, even across chains.
    Child IDs and section IDs are separate namespaces. -/
theorem unique (hist : History cs es) :
    (([0] : ChainId) :: cs.issued).Nodup ∧ (es.issued.map ReplayKey.render).Nodup := by
  obtain ⟨left, right⟩ := invariant hist
  refine ⟨List.nodup_cons.mpr ⟨fun h => ?_, left.unique⟩, ?_⟩
  · have impossible := left.deep _ h
    contradiction
  · rw [List.Nodup, List.pairwise_map]
    apply right.unique.imp_of_mem
    intro a b ha hb diff equal
    have nonempty : ∀ k ∈ es.issued, k ≠ [] := by
      intro k mem eq
      subst k
      exact (by have := right.deep _ mem; contradiction)
    apply diff
    exact Option.some.inj ((ReplayKey.path_roundtrip a (nonempty a ha)).symm.trans
      ((congrArg ReplayKey.parse equal).trans (ReplayKey.path_roundtrip b (nonempty b hb))))

open Admission.Growth

/-- A new spawn cannot overwrite a task owner. The task map may omit
    reserved keys, for example after a failed preparation or a plain call. -/
theorem spawn {s : Store} {g : Admission.Arena} {owner : UInt32} {p key c log}
    (hist : History cs es) (valid : owner.toNat < s.chains.length)
    (registered : ∀ task, g.tasks task ≠ none → task ∈ cs.issued)
    (fits : 4 * (p.length + 1) < 2^63)
    (call : (chain cs es p).next_child_id [] = some ((.ok key, c), log)) :
    allowed s g (.spawn owner key) := by
  refine ⟨valid, ?_⟩
  apply Classical.byContradiction
  intro collision
  have used := registered key collision
  rw [(issued fits call).1] at used
  exact fresh (invariant hist).1 p used

/-- No prior operation touched either counter of an unreserved lineage. -/
private theorem unused (hist : History cs es) (path : ChainId)
    (absent : path ∉ ([0] : ChainId) :: cs.issued) :
    cs.next path = 0 ∧ es.next path = 0 := by
  induction hist with
  | start => exact ⟨rfl, rfl⟩
  | @child cs es p key c log _ known _ _ ih =>
    have old : path ∉ ([0] : ChainId) :: cs.issued := by
      simp [take] at absent
      simp [absent]
    have ne : path ≠ p := fun eq => old (eq.symm ▸ known)
    simpa [take, ne] using ih old
  | @entry cs es p text c log key _ known _ _ ih =>
    have ne : path ≠ p := fun eq => absent (eq.symm ▸ known)
    simpa [take, ne] using ih absent

/-- The zero initialization at start_chain agrees with the history even
    after sibling calls, timers and failed attempts consumed indices. -/
theorem initial {p key c log} (hist : History cs es)
    (known : p ∈ ([0] : ChainId) :: cs.issued)
    (fits : 4 * (p.length + 1) < 2^63)
    (call : (chain cs es p).next_child_id [] = some ((.ok key, c), log)) :
    chain (take cs p c.next_child key) es key = ⟨key, 0, 0⟩ := by
  have real := nonempty (invariant hist).1 known
  have len := List.length_pos_iff.mpr real
  have shape := (issued fits call).1
  have size : key.length = p.length + 1 := by rw [shape]; simp
  have missing : key ∉ ([0] : ChainId) :: cs.issued := by
    intro h
    rcases List.mem_cons.mp h with rfl | h
    · simp only [List.length_singleton] at size
      omega
    · rw [shape] at h
      exact fresh (invariant hist).1 p h
  have diff : key ≠ p := by intro eq; rw [eq] at size; omega
  obtain ⟨left, right⟩ := unused hist key missing
  simp [chain, take, diff, left, right]

/-- Install the emitted key as a task and preserve the link between
    registered owners and the full reservation history. This passes
    directly to the next spawn and the admission counter proof. -/
theorem installed {s t : Store} {g : Admission.Arena} {owner : UInt32}
    {p key c log i limit}
    (hist : History cs es) (arena : Admission.Growth.History s g)
    (known : p ∈ ([0] : ChainId) :: cs.issued)
    (valid : owner.toNat < s.chains.length)
    (registered : ∀ task, g.tasks task ≠ none → task ∈ cs.issued)
    (fits : 4 * (p.length + 1) < 2^63)
    (call : (chain cs es p).next_child_id [] = some ((.ok key, c), log))
    (push : s.push key = .ok (.ok i, t)) :
    let next := take cs p c.next_child key
    let view := install g (.spawn owner key) limit i
    History next es ∧ Admission.Growth.History t view ∧
      (∀ task, view.tasks task ≠ none → task ∈ next.issued) ∧
      (∀ task, g.tasks task ≠ none → view.tasks task = g.tasks task) := by
  have free := spawn (s := s) (g := g) hist valid registered fits call
  refine ⟨.child hist known fits call, .added arena free push, ?_, ?_⟩
  · intro task found
    by_cases same : task = key
    · exact List.mem_cons.mpr (.inl same)
    · exact List.mem_cons.mpr (.inr (registered task (by simpa [install, same] using found)))
  · intro task existed
    have diff : task ≠ key := by
      intro eq
      subst task
      exact existed free.2
    simp [install, diff]

end Runvil.Reservations.FreshPaths
