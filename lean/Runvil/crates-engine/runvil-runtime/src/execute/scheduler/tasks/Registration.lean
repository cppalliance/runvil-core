import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.TimerRegistration

/-! The same per-chain counter supplies timers, calls and spawned tasks.
    Only slots below the arena length are live. A reservation need not
    have a task entry, since a later operation may fail. -/
namespace Runvil.Registration
open Reservations Reservations.FreshPaths TimerRegistration TaskPaths

structure Slots (n : Nat) (chains : Chains) (cs es : Ledger) : Prop where
  history : History cs es
  known : ∀ i : UInt32, i.toNat < n → (chains i).lineage ∈ ([0] : ChainId) :: cs.issued
  counters : ∀ i : UInt32, i.toNat < n → chains i = chain cs es (chains i).lineage
  distinct : ∀ i j : UInt32, i.toNat < n → j.toNat < n →
    (chains i).lineage = (chains j).lineage → i = j
  depth : ∀ i : UInt32, i.toNat < n → (chains i).lineage.length ≤ i.toNat + 1

def Recorded (a : TaskArena) (cs : Ledger) : Prop :=
  ∀ task, a.entries task ≠ none → task ∈ cs.issued

variable {n : Nat} {s : Scheduler} {cs es : Ledger} {id : UInt32}

theorem path_fits (slots : Slots n s.chains cs es) (live : id.toNat < n) :
    4 * ((s.chains id).lineage.length + 1) < 2^63 := by
  have depth := slots.depth id live
  have limit := id.toNat_lt
  omega

def advance (cs : Ledger) (c : Chain) :=
  take cs c.lineage (c.next_child + 1) (key c)

def bump (chains : Chains) (i : UInt32) : Chains :=
  fun j => if j = i then { chains i with next_child := (chains i).next_child + 1 }
           else chains j

private theorem lineage (chains : Chains) (i j : UInt32) :
    (bump chains i j).lineage = (chains j).lineage := by
  unfold bump
  split <;> simp_all

theorem reserve (slots : Slots n s.chains cs es) (recorded : Recorded s.tasks cs)
    (live : id.toNat < n) (room : (s.chains id).next_child.toNat < 2^32 - 1)
    (fits : 4 * ((s.chains id).lineage.length + 1) < 2^63) :
    let c := s.chains id
    let next := advance cs c
    Slots n (bump s.chains id) next es ∧ Recorded s.tasks next ∧
      s.tasks.entries (key c) = none ∧
      (∀ j : UInt32, j.toNat < n → (s.chains j).lineage ≠ key c) ∧
      chain next es (key c) = ⟨key c, 0, 0⟩ := by
  have parent := slots.known id live
  have counters := slots.counters id live
  have step : (chain cs es (s.chains id).lineage).next_child_id [] =
      some ((.ok (key (s.chains id)), {s.chains id with
        next_child := (s.chains id).next_child + 1}), charge (s.chains id)) := by
    rw [← counters]
    exact child (s.chains id) [] room fits
  have hist := History.child slots.history parent fits step
  have absent := (List.nodup_cons.mp (invariant hist).1.unique).1
  have unused : ∀ j : UInt32, j.toNat < n → (s.chains j).lineage ≠ key (s.chains id) := by
    intro j valid eq
    have old := slots.known j valid
    rw [eq] at old
    rcases List.mem_cons.mp old with root | mem
    · exact (List.nodup_cons.mp (unique hist).1).1 (List.mem_cons.mpr (.inl root.symm))
    · exact absent mem
  refine ⟨⟨hist, ?_, ?_, ?_, ?_⟩, ?_, ?_, unused, initial slots.history parent fits step⟩
  · intro j valid
    rw [lineage]
    exact List.mem_cons.mp (slots.known j valid) |>.elim
      (fun h => List.mem_cons.mpr (.inl h))
      (fun h => List.mem_cons.mpr (.inr (List.mem_cons.mpr (.inr h))))
  · intro j valid
    rw [lineage]
    by_cases same : j = id
    · subst j
      have entry := congrArg Chain.next_entry counters
      simp [bump, advance, take, chain, entry]
    · have diff := mt (slots.distinct j id valid live) same
      simpa [bump, same, chain, advance, take, diff] using slots.counters j valid
  · intro i j hi hj eq
    rw [lineage, lineage] at eq
    exact slots.distinct i j hi hj eq
  · intro j valid
    rw [lineage]
    exact slots.depth j valid
  · exact fun task h => List.mem_cons.mpr (.inr (recorded task h))
  · exact Classical.byContradiction fun present => absent (recorded _ present)

theorem root (chains : Chains) (first : chains 0 = ⟨[0], 0, 0⟩) :
    Slots 1 chains zero zero := by
  have only : ∀ i : UInt32, i.toNat < 1 → i = 0 := by
    intro i hi
    exact UInt32.toNat_inj.mp (by simp; omega)
  refine ⟨.start, ?_, ?_, ?_, ?_⟩
  · intro i hi; rw [only i hi, first]; exact .head _
  · intro i hi; rw [only i hi, first]; rfl
  · intro i j hi hj _; exact (only i hi).trans (only j hj).symm
  · intro i hi; rw [only i hi, first]; decide

def append (chains : Chains) (i : UInt32) (p : ChainId) : Chains :=
  fun j => if j = i then ⟨p, 0, 0⟩ else chains j

/-- A new chain is indexed by the old arena length. Calls can share a
    task with the parent, but never a lineage or counter pair. -/
theorem extend (slots : Slots n s.chains cs es) (recorded : Recorded s.tasks cs)
    (live : id.toNat < n) (room : (s.chains id).next_child.toNat < 2^32 - 1)
    {i : UInt32} (index : i.toNat = n) :
    let c := s.chains id
    Slots (n + 1) (append (bump s.chains id) i (key c)) (advance cs c) es := by
  obtain ⟨old, _, _, diff, init⟩ := reserve slots recorded live room (path_fits slots live)
  have before : ∀ j : UInt32, j.toNat < n + 1 → j ≠ i → j.toNat < n := by
    intro j hj ne
    have := mt UInt32.toNat_inj.mp ne
    omega
  refine ⟨old.history, ?_, ?_, ?_, ?_⟩
  · intro j hj
    by_cases same : j = i
    · simp [append, same, advance, take]
    · simpa [append, same] using old.known j (before j hj same)
  · intro j hj
    by_cases same : j = i
    · simpa [append, same] using init.symm
    · simpa [append, same] using old.counters j (before j hj same)
  · intro j k hj hk eq
    by_cases left : j = i <;> by_cases right : k = i
    · exact left.trans right.symm
    · exact False.elim (diff k (before k hk right) (by simpa [append, left, right, lineage] using eq.symm))
    · exact False.elim (diff j (before j hj left) (by simpa [append, left, right, lineage] using eq))
    · exact old.distinct j k (before j hj left) (before k hk right)
        (by simpa [append, left, right] using eq)
  · intro j hj
    by_cases same : j = i
    · have := slots.depth id live
      simp only [append, same, ite_true, key, List.length_append, List.length_singleton]
      omega
    · simpa [append, same] using old.depth j (before j hj same)

/-- Installation at a reserved key preserves every previous entry, including
    the owner, outcome, and reply clock of completed tasks. -/
theorem put {a b : TaskArena} {c : Chain}
    (recorded : Recorded a (advance cs c)) (free : a.entries (key c) = none)
    (other : ∀ j, j ≠ key c → b.entries j = a.entries j) :
    Recorded b (advance cs c) ∧
    (∀ j, a.entries j ≠ none → b.entries j = a.entries j) := by
  constructor
  · intro j present
    by_cases same : j = key c
    · exact List.mem_cons.mpr (.inl same)
    · rw [other j same] at present
      exact recorded j present
  · intro j old
    exact other j (fun eq => old (eq.symm ▸ free))

def timerLedger (cs : Ledger) (c : Chain) : Except TimerRegistration.Failure TaskId → Ledger
  | .error (.child _) => cs
  | _ => advance cs c

/-- The extracted result determines whether a reservation was consumed.
    A rejected issue burns a key. Counter exhaustion leaves even the
    reservation ledger alone. No timer path changes an older task. -/
theorem timer (slots : Slots n s.chains cs es) (recorded : Recorded s.tasks cs)
    (live : id.toNat < n)
    {duration : Nat} {result out log}
    (run : s.prepare_timer id duration [] = some ((result, out), log)) :
    let c := s.chains id
    let next := timerLedger cs c result
    Slots n out.chains next es ∧ Recorded out.tasks next ∧
      (∀ j, s.tasks.entries j ≠ none → out.tasks.entries j = s.tasks.entries j) ∧
      match result with
      | .ok task => s.tasks.entries task = none ∧
          ∃ effect, s.grant = some effect ∧ out.tasks.entries task = some (row id effect)
      | .error _ => out.tasks = s.tasks := by
  have fits := path_fits (s := s) slots live
  by_cases room : (s.chains id).next_child.toNat < 2^32 - 1
  · obtain ⟨bumped, kept, free, _⟩ := reserve slots recorded live room fits
    rw [prepare s id duration room fits] at run
    cases grant : s.grant with
    | none =>
      rw [grant] at run
      cases run
      exact ⟨bumped, kept, fun _ _ => rfl, rfl⟩
    | some effect =>
      rw [grant] at run
      cases run
      have ins := insert s.tasks (key (s.chains id)) id effect []
      obtain ⟨all, old⟩ := put kept free ins.2.2.2.2
      exact ⟨bumped, all, old, free, effect, rfl, ins.2.1⟩
  · have bound := (s.chains id).next_child.toNat_lt
    rw [exhausted s id duration (by omega)] at run
    cases run
    exact ⟨slots, recorded, fun _ _ => rfl, rfl⟩

end Runvil.Registration
