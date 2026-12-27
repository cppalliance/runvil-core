import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.Spawn
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Children

/-! Interpret dispatch_call and dispatch_execute changes on the same
    arena as timers and workers. The checked child adapter fixes the
    installed fields. The projection ends before any inline recovery. -/
namespace Runvil.Registration.ChildLinks
open Children Spawn TimerRegistration Reservations.FreshPaths

variable {w : World} {g : Admission.Arena} {cs es : Ledger} {owner : UInt32}

def inherited (w : World) (g : Admission.Arena) (owner i : UInt32) : World :=
  let s := w.scheduler
  let chains := append (bump s.chains owner) i (key (s.chains owner))
  ⟨{ s with chains }, { w.arena with chains := w.arena.chains ++ [(g.chains owner).task] },
    w.queue⟩

def called (g : Admission.Arena) (owner i : UInt32) :=
  Admission.Growth.install g (.call owner) (g.chains owner).concurrency i

private theorem add (link : Linked w cs es g) (live : owner.toNat < w.arena.chains.length)
    (room : (w.scheduler.chains owner).next_child.toNat < 2^32 - 1)
    (space : w.arena.chains.length < w.arena.max_chains)
    {i : UInt32} (index : i.toNat = w.arena.chains.length) :
    Linked (inherited w g owner i) (advance cs (w.scheduler.chains owner)) es
      (called g owner i) := by
  have fits := path_fits link.slots live
  have reach := (Admission.Growth.invariant link.growth).reachable
  have pushed := ChainCapacity.push_exact w.arena (g.chains owner).task
    (Nat.le_of_eq (ChainCapacity.bounded reach).1)
  have idEq : UInt32.ofNat w.arena.chains.length = i := by
    rw [← index, UInt32.ofNat_toNat]
  rw [ite_eq_left space, idEq] at pushed
  refine ⟨?_, (reserve link.slots link.recorded live room fits).2.1,
    Admission.Growth.History.added (k := .call owner) link.growth live pushed, link.owners⟩
  simpa only [inherited, List.length_append, List.length_singleton] using
    extend link.slots link.recorded live room index

/-- A late failure consumes the lineage without installing anything.
    A successful direct call or execute shares the parent's task while
    the live child lineage is fresh, even after an earlier failed setup. -/
theorem dispatch {E : Type} (p : Setup E) (mode : Mode) (ready : List UInt32)
    (link : Linked w cs es g) (live : owner.toNat < w.arena.chains.length)
    (counter : p.nextChild = (w.scheduler.chains owner).next_child.toNat)
    (count : p.count = w.arena.chains.length) (cap : p.capacity = w.arena.max_chains) :
    let c := w.scheduler.chains owner
    let next := advance cs c
    let (error, change) := Children.dispatch p mode ready
    match change.installed with
    | none => error.isSome ∧ change.ready = ready ∧
        (change.nextChild = c.next_child.toNat ∨
          (change.nextChild = c.next_child.toNat + 1 ∧
           Linked (refused w owner) next es g))
    | some i => error = none ∧ change.nextChild = c.next_child.toNat + 1 ∧
        change.ready = ready ++ [i] ∧ i.toNat = w.arena.chains.length ∧
        Linked (inherited w g owner i) next es (called g owner i) ∧
        ((called g owner i).chains i).task = (g.chains owner).task ∧
        (∀ j : UInt32, j.toNat < w.arena.chains.length →
          (w.scheduler.chains j).lineage ≠ key c) := by
  rw [dispatch_exact]
  cases earlyResult : (early mode).findSome? p.issue with
  | some e => exact ⟨rfl, rfl, .inl counter⟩
  | none =>
    have ok := List.findSome?_eq_none_iff.mp earlyResult
    have good := ok .lineage (by cases mode <;> simp [early])
    simp [Setup.issue] at good
    have room : (w.scheduler.chains owner).next_child.toNat < 2^32 - 1 := by omega
    obtain ⟨slots, all, _, fresh, _⟩ := reserve link.slots link.recorded live room
      (path_fits link.slots live)
    cases lateResult : (late mode).findSome? p.issue with
    | some e =>
      exact ⟨rfl, rfl, .inr ⟨by simp [counter], slots, all, link.growth, link.owners⟩⟩
    | none =>
      have passed := List.findSome?_eq_none_iff.mp lateResult
      have space := passed .capacity (by cases mode <;> simp [late])
      have fit := passed .index (by cases mode <;> simp [late])
      simp [Setup.issue] at space fit
      have index : (UInt32.ofNat p.count).toNat = w.arena.chains.length :=
        (Nat.mod_eq_of_lt fit).trans count
      exact ⟨rfl, by simp [counter], rfl, index, add link live room (by omega) index,
        by simp [called, Admission.Growth.install, Admission.Growth.frame], fresh⟩

def entered (w : World) (i : UInt32) (next : Reservations.Chain) : World :=
  {w with scheduler := {w.scheduler with
    chains := fun j => if j = i then next else w.scheduler.chains j}}

/-- The caller consumes the section ID before trying to build the frame.
    A failed frame is therefore covered by the same freshness guarantee.
    Exhaustion is handled by Reservations.entry_full without a write. -/
theorem section_id (link : Linked w cs es g) (live : owner.toNat < w.arena.chains.length)
    {text next log}
    (run : (w.scheduler.chains owner).next_entry_id [] = some ((.ok text, next), log)) :
    let c := w.scheduler.chains owner
    let path := c.lineage ++ [c.next_entry]
    text ∉ es.issued.map ReplayKey.render ∧
    ReplayKey.parse text = some path ∧
    text.length ≤ 11 * (owner.toNat + 1) + 10 ∧
    next.next_child = c.next_child ∧
    Linked (entered w owner next) cs (take es c.lineage next.next_entry path) g := by
  have known := link.slots.known owner live
  have real : (w.scheduler.chains owner).lineage ≠ [] := by
    intro eq
    rw [eq] at known
    rcases List.mem_cons.mp known with impossible | issued
    · contradiction
    · have := (invariant link.slots.history).1.deep _ issued
      contradiction
  have room : (w.scheduler.chains owner).next_entry.toNat < 2^32 - 1 := by
    have bound := (w.scheduler.chains owner).next_entry.toNat_lt
    apply Classical.byContradiction
    intro full
    rw [Reservations.entry_full _ _ (by omega)] at run
    cases run
  obtain ⟨step, decode, size⟩ := Reservations.entry _ [] room real
  rw [step] at run
  cases run
  have call := step
  conv at call => lhs; rw [link.slots.counters owner live]
  have hist := History.entry link.slots.history known call decode
  have unused := (List.nodup_cons.mp (unique hist).2).1
  have depth := link.slots.depth owner live
  refine ⟨unused, decode, by omega, rfl,
    ⟨hist, ?_, ?_, ?_, ?_⟩, link.recorded, link.growth, link.owners⟩
  · intro j hj
    by_cases same : j = owner
    · simpa [entered, same] using known
    · simpa [entered, same] using link.slots.known j hj
  · intro j hj
    by_cases same : j = owner
    · subst j
      have child := congrArg Reservations.Chain.next_child (link.slots.counters owner live)
      simp [entered, chain, take, child]
    · have diff := mt (link.slots.distinct j owner hj live) same
      simpa [entered, same, chain, take, diff] using link.slots.counters j hj
  · intro i j hi hj eq
    apply link.slots.distinct i j hi hj
    by_cases a : i = owner
    · by_cases b : j = owner
      · rw [a, b]
      · simpa [entered, a, b] using eq
    · by_cases b : j = owner <;> simpa [entered, a, b] using eq
  · intro j hj
    by_cases same : j = owner
    · simpa [entered, same] using depth
    · simpa [entered, same] using link.slots.depth j hj

end Runvil.Registration.ChildLinks
