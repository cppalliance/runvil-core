import Runvil.«crates-engine».«runvil-engine-types».src.Emitter

/-! Specification and refinement of the extracted Stamps::grant. Serialize the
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

/-- Read the extracted decisions in lock order. On failure the sink records
    a RunFailed with the supplied root key. Include even calls made by
    teardown after the limit. Closed attempts publish nothing. -/
def emitted (s : Stamps Event) : List TaskId → Trace
  | [] => ⟨[], none⟩
  | t :: ts =>
    let (decision, next) := s.grant t [0]
    let rest := emitted next ts
    match decision with
    | .Issued key => ⟨key :: rest.keys, rest.exhausted⟩
    | .Limit key => ⟨key :: rest.keys, some t⟩
    | .Closed => rest

/-- The lock protects the closed bit as well as the counters. Even a call
    for another task after exhaustion leaves the buffer unchanged. -/
theorem closed (b : EventBuffer Event) (t root : TaskId) :
    (Stamps.mk b true).grant t root = (Grant.Closed, ⟨b, true⟩) := rfl

private theorem silent (b : EventBuffer Event) (ts : List TaskId) :
    emitted ⟨b, true⟩ ts = ⟨[], none⟩ := by
  induction ts with
  | nil => rfl
  | cons t ts ih => exact ih

private theorem allowed (b : EventBuffer Event) (t : TaskId)
    (room : (counter b t).toNat < 2^32 - 1) :
    (Stamps.mk b false).grant t [0] =
      (Grant.Issued (b.next_provenance t).1, ⟨(b.next_provenance t).2, false⟩) := by
  have ne : counter b t ≠ (4294967295 : UInt32) := by
    intro h
    rw [h] at room
    contradiction
  simp [Stamps.grant, bind, pure, allocation, ne]

private theorem exhausted (b : EventBuffer Event) (t : TaskId)
    (full : ¬ (counter b t).toNat < 2^32 - 1) :
    ∃ b', (Stamps.mk b false).grant t [0] =
      (Grant.Limit (b.next_provenance [0]).1, ⟨b', true⟩) := by
  have eq : counter b t = (4294967295 : UInt32) := by
    have := (counter b t).toNat_lt
    apply UInt32.toNat_inj.mp
    change (counter b t).toNat = 4294967295
    omega
  have same : counter (b.next_provenance t).2 [0] = counter b [0] := by
    rw [allocation]
    simp only [counter, Std.HashMap.getElem?_insert]
    by_cases h : t = [0]
    · subst t
      change (if [0] == [0] then some (saturatingAdd (counter b [0]) 1) else b.seqs[[0]]?).getD 0 =
        counter b [0]
      rw [eq]
      rfl
    · simp [h]
  refine ⟨(((b.next_provenance t).2).next_provenance [0]).2, ?_⟩
  have root : (((b.next_provenance t).2).next_provenance [0]).1 =
      (b.next_provenance [0]).1 := by
    rw [allocation _ [0], allocation b [0], same]
  have seq : (b.next_provenance t).1.seq = (4294967295 : UInt32) := by rw [allocation, eq]
  simp only [Stamps.grant, bind, Bool.false_eq_true, ↓reduceIte]
  cases hx : b.next_provenance t with
  | mk k next =>
    rw [hx] at seq root
    change k.seq = 4294967295 at seq
    simp only [seq, ↓reduceIte]
    cases hy : next.next_provenance [0] with
    | mk p final =>
      change (next.next_provenance [0]).1 = _ at root
      rw [hy] at root
      exact congrArg (fun k => (Grant.Limit k, Stamps.mk final true)) root

/-- Every extracted trace implements the stop rule, including the cause of
    failure, the one terminal key and the absence of subsequent output. -/
theorem implements_limit (b : EventBuffer Event) (ts : List TaskId) :
    emitted ⟨b, false⟩ ts = run b ts := by
  induction ts generalizing b with
  | nil => rfl
  | cons t ts ih =>
    by_cases room : (counter b t).toNat < 2^32 - 1
    · rw [emitted, run, allowed b t room, ite_eq_left room]
      simp only [ih]
    · obtain ⟨b', stop⟩ := exhausted b t room
      rw [emitted, run, stop, ite_eq_right room]
      simp only [silent]

theorem no_duplicate_stamps (b : EventBuffer Event) (ts : List TaskId) :
    (emitted ⟨b, false⟩ ts).keys.Nodup := by
  rw [implements_limit]
  exact unique_keys b ts

/-- Run the extracted grant on every request, including cleanup attempts
    after closure. Only the proof keeps a log of the copied paths. -/
def copies (s : Stamps Event) : List TaskId → List TaskId → List TaskId
  | [], prior => prior
  | t :: ts, prior =>
    let ((_, next), log) := s.grantWork t [0] prior
    copies next ts log

private def records (i : TaskId) : Grant → Prop
  | .Closed => False
  | .Issued p | .Limit p => p.task = i

private theorem registered {s u : Stamps Event} {t : TaskId} {d : Grant}
    (call : s.grant t [0] = (d, u)) (i : TaskId) :
    i ∈ u.buffer.seqs ↔ i ∈ s.buffer.seqs ∨ records i d := by
  cases s with
  | mk b closed =>
    cases closed
    · simp only [Stamps.grant, bind, pure, Bool.false_eq_true, ↓reduceIte, allocation] at call
      split at call
      · rename_i full
        have seen : t ∈ b.seqs := by
          rw [Std.HashMap.mem_iff_isSome_getElem?]
          unfold counter at full
          cases h : b.seqs[t]? with
          | none => rw [h] at full; contradiction
          | some => rfl
        cases call
        simp [records, Std.HashMap.mem_insert]
        grind
      · cases call
        simp [records, Std.HashMap.mem_insert, or_comm]
    · cases call
      simp [records]

private theorem count_step (b c : EventBuffer Event) (log rest : List TaskId)
    (p : Provenance) (i : TaskId) (mem : i ∈ c.seqs ↔ i ∈ b.seqs ∨ p.task = i) :
    (log ++ ((if b.seqs[p.task]?.isSome then [] else [p.task]) ++ [p.task])).count i +
      rest.count i + (if i ∈ c.seqs ∨ i ∉ rest then 0 else 1) =
    log.count i + (p.task :: rest).count i +
      (if i ∈ b.seqs ∨ i ∉ p.task :: rest then 0 else 1) := by
  by_cases eq : p.task = i
  · subst i
    by_cases seen : p.task ∈ b.seqs <;>
      simp [List.count_append, mem, seen] <;> omega
  · split <;> simp [List.count_append, mem, eq, Ne.symm eq]

/-- In any interleaving, each published key costs one copy of its own
    path. A task absent from the initial map costs one extra copy exactly
    when its first key appears, even for a terminal root stamp. -/
theorem path_copies (s : Stamps Event) (ts prior : List TaskId) (i : TaskId) :
    let output := (emitted s ts).keys.map Provenance.task
    (copies s ts prior).count i = prior.count i + output.count i +
      (if i ∈ s.buffer.seqs ∨ i ∉ output then 0 else 1) := by
  induction ts generalizing s prior with
  | nil => simp [copies, emitted]
  | cons t ts ih =>
    rw [copies, grant_work, emitted]
    cases call : s.grant t [0] with
    | mk d u =>
      dsimp only
      rw [ih]
      have mem := registered call i
      cases d with
      | Closed => simp [charge, records, mem]
      | Issued p => exact count_step s.buffer u.buffer prior _ p i mem
      | Limit p => exact count_step s.buffer u.buffer prior _ p i mem

private theorem once (ids : List TaskId) (i : TaskId) :
    ids.eraseDups.count i = if i ∈ ids then 1 else 0 := by
  cases ids with
  | nil => simp
  | cons a rest =>
    rw [List.eraseDups_cons, List.count_cons, once]
    by_cases eq : a = i
    · subst a; simp
    · simp [eq, Ne.symm eq]
termination_by ids.length
decreasing_by exact Nat.lt_succ_of_le (List.length_filter_le ..)

/-- Path components copied for stamps and counter keys, excluding map
    overhead. Only distinct, previously unregistered paths pay twice on
    first use. The proof log itself does not exist at runtime. -/
theorem copied_words (s : Stamps Event) (ts : List TaskId) :
    let output := (emitted s ts).keys.map Provenance.task
    let newKeys := (output.filter (fun i => !(s.buffer.seqs.contains i))).eraseDups
    ((copies s ts []).map List.length).sum =
      (output.map List.length).sum + (newKeys.map List.length).sum := by
  intro output newKeys
  have perm : (copies s ts []).Perm (output ++ newKeys) := by
    apply List.perm_iff_count.mpr
    intro i
    rw [path_copies, List.count_append, once]
    by_cases seen : i ∈ s.buffer.seqs <;> by_cases present : i ∈ output <;>
      simp [seen, present, ← show output = (emitted s ts).keys.map Provenance.task from rfl]
  rw [(perm.map List.length).sum_nat, List.map_append, List.sum_append]

end Runvil.Emitter.Limit
