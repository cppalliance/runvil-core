import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.RoundGuard

/-! A writer uses the emitter at its slot *when it runs*. Chain creation
    can intervene between stamps. The input is a serialization in sink order.
    In this projection only arena pushes affect the vector of emitter tasks.
    A report spends from the shared counter without issuing an effect. -/
namespace Runvil.GrowingArena
open ChainCapacity EffectSources Emitter

private def stamp (s : Sink) (task : TaskId) :=
  (Record.stampEffect ⟨⟨s, [0], "", 0⟩, task⟩ []).1

abbrev Event (E : Type) := History.Event Provenance E

def keys {E : Type} (xs : List (Event E)) :=
  (xs.flatMap History.Event.created).map Extracted.Issued.provenance

/-- Record completed writer calls in sink order. A successful writer
    supplies its own provenance. An unrelated table event creates no ID. -/
inductive Trace {E : Type} : Arena → Sink → Arena → List (Event E) → List TaskId → Prop where
  | stop {a s} : Trace a s a [] []
  | push {a mid final s xs tasks task result} :
      a.push task = .ok (result, mid) → Trace mid s final xs tasks → Trace a s final xs tasks
  | issue {a final s xs tasks task} (site : Site) (id : UInt64) (effect : E) (index : UInt32) :
      a.chains[index.toNat]? = some task →
      Trace a (s.grant task [0]).2 final xs tasks →
      Trace a s final ((forwarded site (stamp s task)).map (fun k => .issue ⟨id, k, effect⟩) ++ xs) (task :: tasks)
  | report {a final s xs tasks} (task : TaskId) :
      Trace a (s.grant task [0]).2 final xs tasks → Trace a s final xs (task :: tasks)
  | table {a final s xs tasks} (event : Event E) :
      event.created = [] → Trace a s final xs tasks → Trace a s final (event :: xs) tasks

variable {a final : Arena} {s : Sink} {E : Type} {xs : List (Event E)} {tasks : List TaskId}

/-- Replaying at the final arena preserves every previously observed
    emitter and every writer key, including their order. -/
theorem snapshot (start : Reachable a) (trace : Trace a s final xs tasks) :
    Reachable final ∧ a.chains <+: final.chains ∧
      ∃ ops : List (Attempt final), writes s ops = keys xs ∧ ops.map owner = tasks := by
  induction trace with
  | stop => exact ⟨start, List.prefix_refl _, [], rfl, rfl⟩
  | @push a mid final s xs tasks task result added _ ih =>
    obtain ⟨last, more, replay⟩ := ih (.step start added)
    have grows : a.chains <+: mid.chains := by
      rw [push_exact a task (Nat.le_of_eq (bounded start).1)] at added
      split at added <;> cases added
      · exact ⟨[task], rfl⟩
      · exact List.prefix_refl _
    exact ⟨last, grows.trans more, replay⟩
  | @issue a final s xs tasks task site id effect index found _ ih =>
    obtain ⟨last, preserve, ops, replay, names⟩ := ih start
    obtain ⟨tail, eq⟩ := preserve
    have seen : final.chains[index.toNat]? = some task := by
      rw [← eq, List.getElem?_append_left (List.getElem?_eq_some_iff.mp found).choose, found]
    obtain ⟨lt, value⟩ := List.getElem?_eq_some_iff.mp seen
    refine ⟨last, ⟨tail, eq⟩, .write site ⟨index.toNat, lt⟩ :: ops, ?_⟩
    simp [writes, owner, select, value, replay, names]
    unfold stamp keys
    cases site <;> cases (Record.stampEffect ⟨⟨s, [0], "", 0⟩, task⟩ []).1 <;>
      simp [forwarded, History.Event.created]
  | report task _ ih =>
    obtain ⟨last, preserve, ops, replay, names⟩ := ih start
    exact ⟨last, preserve, .other task :: ops, replay, by simp [owner, names]⟩
  | table event free _ ih =>
    simpa [keys, free] using ih start

/-- A closing sink cannot be reopened by creating a new task. -/
theorem closed_after_growth {b : Buffer} (start : Reachable a)
    (trace : Trace a ⟨b, true⟩ final xs tasks) : xs.flatMap History.Event.created = [] := by
  obtain ⟨_, _, ops, eq, _⟩ := snapshot start trace
  simpa [keys] using eq.symm.trans (EffectSources.closed b ops)

variable {A : Type} {b : Buffer} {handle : Cancel.CancelHandle}
    {t : Rounds.Table A E} {r : Cancel.Reads}

/-- The effect and round counters have room after interleaved creation,
    registration, reporting and cancellation. -/
theorem room (start : Reachable a) (trace : Trace a ⟨b, false⟩ final xs tasks)
    (run : RoundGuard.Drive handle Registration.empty xs t r) :
    t.next_effect.toNat + 1 < 2^64 ∧ t.next_round.toNat + 1 < 2^64 := by
  obtain ⟨last, _, ops, eq, _⟩ := snapshot start trace
  exact RoundGuard.room run last (b := b) (ops := ops) (by unfold Linked; rw [eq]; exact List.Sublist.refl _)

private theorem subset_keys (ops : List (Attempt final)) (st : Sink) :
    (writes st ops).Sublist (Limit.emitted st (ops.map owner)).keys := by
  induction ops generalizing st with
  | nil => exact .slnil
  | cons op ops ih =>
    simp only [writes, List.map_cons, Limit.emitted, Record.stamp_result]
    specialize ih (st.grant (owner op) [0]).2
    cases e : st.grant (owner op) [0] with
    | mk decision next =>
      rw [e] at ih
      cases decision with
      | Closed => cases op with
        | other => exact ih
        | write site => cases site <;> exact ih
      | Limit key => cases op with
        | other => exact ih.cons key
        | write site => cases site <;> exact ih.cons key
      | Issued key => cases op with
        | other => exact ih.cons key
        | write site => cases site <;> exact ih.cons_cons key

/-- Reports can leave gaps. Even when several chains share an emitter,
    the two writers cannot issue effects under the same replay key. -/
theorem unique (start : Reachable a) (trace : Trace a ⟨b, false⟩ final xs tasks) :
    (keys xs).Nodup := by
  obtain ⟨_, _, ops, issued, _⟩ := snapshot start trace
  rw [← issued]
  exact (Limit.no_duplicate_stamps b (ops.map owner)).sublist (subset_keys ops _)

/-- Effects already returned to the caller and those still queued share
    no replay key, even across teardown and interleaved chain growth. -/
theorem poll_keys (start : Reachable a) (trace : Trace a ⟨b, false⟩ final xs tasks)
    (run : History.Runs Registration.empty xs t) :
    ((xs.flatMap History.Event.returned ++ t.issued.toList).map Extracted.Issued.provenance).Nodup := by
  rw [History.issue_conservation run]
  exact unique start trace

private theorem distinct_sublist (ids : List TaskId) : ids.eraseDups.Sublist ids := by
  cases ids with
  | nil => exact .slnil
  | cons x xs =>
    rw [List.eraseDups_cons]
    exact ((distinct_sublist _).trans (List.filter_sublist ..)).cons_cons x
termination_by ids.length
decreasing_by
  simp only [List.length_cons]
  exact Nat.lt_succ_of_le (List.length_filter_le ..)

private theorem sum_bound {xs ys : List Nat} (h : xs.Sublist ys) : xs.sum ≤ ys.sum := by
  induction h with
  | slnil => exact Nat.le_refl _
  | cons _ _ ih => simp only [List.sum_cons]; omega
  | cons_cons _ _ ih => simp only [List.sum_cons]; omega

/-- All effect stamps are among the emitted keys. Across reports and both
    writers, shared task paths cost one copy per published key plus one per
    newly registered path. Arena growth itself consumes no stamp copies. -/
theorem copy_budget (start : Reachable a) (trace : Trace a ⟨b, false⟩ final xs tasks) :
    let output := (Limit.emitted ⟨b, false⟩ tasks).keys
    let paths := output.map Provenance.task
    let fresh := (paths.filter (fun i => !(b.seqs.contains i))).eraseDups
    let words := ((Limit.copies ⟨b, false⟩ tasks []).map List.length).sum
    (keys xs).Sublist output ∧ words = (paths.map List.length).sum + (fresh.map List.length).sum ∧
      words ≤ 2 * (paths.map List.length).sum := by
  intro output paths fresh words
  obtain ⟨_, _, ops, issued, names⟩ := snapshot start trace
  have sub : (keys xs).Sublist output := by
    unfold output
    rw [← issued, ← names]
    exact subset_keys ops _
  have budget : words = (paths.map List.length).sum + (fresh.map List.length).sum :=
    Limit.copied_words _ _
  have subset : fresh.Sublist paths := (distinct_sublist _).trans (List.filter_sublist ..)
  have bound := sum_bound (subset.map List.length)
  exact ⟨sub, budget, by omega⟩

end Runvil.GrowingArena
