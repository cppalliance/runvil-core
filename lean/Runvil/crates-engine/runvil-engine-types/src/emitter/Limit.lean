import Runvil.«crates-engine».«runvil-engine-types».src.Emitter

/-! Proposed limit, absent from the current Rust emitter. Serialize the
    check and allocation under the same lock. On the first exhausted task
    stop ordinary emission across the run. Allow only a final failure event
    from the root. This trace is proof data, not a runtime history to store. -/
namespace Runvil.Emitter.Limit

structure Trace where
  keys : List Provenance
  exhausted : Option TaskId

variable {Event : Type}

def run (b : EventBuffer Event) : List TaskId → Trace
  | [] => ⟨[], none⟩
  | t :: ts =>
    if (counter b t).toNat < 2^32 - 1 then
      let issued := b.next_provenance t
      let rest := run issued.2 ts
      ⟨issued.1 :: rest.keys, rest.exhausted⟩
    else
      ⟨[(b.next_provenance [0]).1], some t⟩

private theorem advance (b : EventBuffer Event) (t u : TaskId)
    (room : (counter b t).toNat < 2^32 - 1) :
    (counter (b.next_provenance t).2 u).toNat =
      (counter b u).toNat + if t = u then 1 else 0 := by
  rw [allocation]
  change ((b.seqs.insert t (saturatingAdd (counter b t) 1))[u]?.getD 0).toNat = _
  rw [Std.HashMap.getElem?_insert]
  by_cases eq : t = u
  · subst u
    simp only [beq_self_eq_true, ite_true, Option.getD_some, saturatingAdd,
      UInt32.toNat_one, UInt32.toNat_ofNat', eq_self]
    rw [Nat.mod_eq_of_lt (by omega)]
    omega
  · simp [eq, counter]

/-- The cap is per task and exact. An arbitrary interleaving of other tasks
    cannot cause a premature stop. -/
theorem accepts_iff (b : EventBuffer Event) (ts : List TaskId) :
    (run b ts).exhausted = none ↔
      ∀ u, (counter b u).toNat + ts.count u ≤ 2^32 - 1 := by
  induction ts generalizing b with
  | nil =>
    simp only [run, List.count_nil, Nat.add_zero, true_iff]
    intro u
    have := (counter b u).toNat_lt
    omega
  | cons t ts ih =>
    rw [run]
    split
    next room =>
      rw [ih]
      apply forall_congr'
      intro u
      rw [advance b t u room, List.count_cons]
      by_cases eq : t = u <;> simp [eq] <;> omega
    next full =>
      constructor
      · intro h; cases h
      · intro bound
        specialize bound t
        rw [List.count_cons_self] at bound
        omega

private theorem fresh (b : EventBuffer Event) (ts : List TaskId) :
    (run b ts).keys.Nodup ∧
    ∀ p ∈ (run b ts).keys, (counter b p.task).toNat ≤ p.seq.toNat := by
  induction ts generalizing b with
  | nil => simp [run]
  | cons t ts ih =>
    rw [run]
    split
    next room =>
      obtain ⟨unique, lower⟩ := ih (b.next_provenance t).2
      have key : (b.next_provenance t).1 = ⟨t, counter b t⟩ := by rw [allocation]
      simp only [List.nodup_cons, List.mem_cons, key]
      refine ⟨⟨?_, unique⟩, ?_⟩
      · intro mem
        have bound := lower _ mem
        rw [advance b t _ room] at bound
        simp at bound
        omega
      · intro p member
        rcases member with rfl | mem
        · exact Nat.le_refl _
        · have bound := lower p mem
          rw [advance b t _ room] at bound
          omega
    next full =>
      rw [allocation]
      simp

/-- Even a failure triggered by a child when the root is also at its
    limit has a distinct key. Covers every finite order of requests. -/
theorem unique_keys (b : EventBuffer Event) (ts : List TaskId) :
    (run b ts).keys.Nodup := (fresh b ts).1

/-- A failed run cannot mint any more keys. The first exhaustion and the
    entire published trace survive any number of later requests unchanged. -/
theorem failure_is_final (b : EventBuffer Event) (xs ys : List TaskId) (t : TaskId)
    (failed : (run b xs).exhausted = some t) :
    run b (xs ++ ys) = run b xs := by
  induction xs generalizing b with
  | nil => cases failed
  | cons u xs ih =>
    rw [List.cons_append, run, run]
    rw [run] at failed
    split
    next room =>
      rw [ite_eq_left room] at failed
      exact congrArg (fun rest : Trace =>
        Trace.mk ((b.next_provenance u).1 :: rest.keys) rest.exhausted)
        (ih (b.next_provenance u).2 failed)
    next full => rfl

end Runvil.Emitter.Limit
