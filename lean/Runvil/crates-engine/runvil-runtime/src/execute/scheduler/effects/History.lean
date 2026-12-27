import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Issue
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Orphan
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Drain

/-! Histories record successful calls to the extracted methods. A poll
    records what take_step actually returned. Neither the order of replies
    nor the caller's adherence to the protocol is assumed. -/
namespace Runvil.History
open Extracted

variable {A P E : Type}
abbrev State (A P E : Type) := EffectTable (Entries A) (Issued P E)

inductive Event (P E : Type) where
  | issue (item : Issued P E)
  | answer (id : UInt64)
  | withdraw (id : UInt64)
  | teardown
  | poll (items : List (Issued P E)) (ids : List UInt64)
  | round

inductive Call : State A P E → Event P E → State A P E → Prop where
  | issue {s t c p e r i} (call : s.issue c p e r = .ok (i, t)) :
      Call s (.issue ⟨i, p, e⟩) t
  | answer {s t i a} (call : s.arrive Router.removeEntry i = .ok (a, t)) :
      Call s (.answer i) t
  | withdraw {s t i release} (call : s.orphan i = .ok (release, t)) :
      Call s (.withdraw i) t
  | teardown {s t} (call : s.orphan_all = .ok t) : Call s .teardown t
  | poll {s t items ids} (call : s.take_step = .ok ((items, ids), t)) :
      Call s (.poll items.toList ids.toList) t
  | round {s t} {O : Type} {o : O} {r} (call : s.number_round o = .ok (r, t)) :
      Call s .round t

inductive Runs (s : State A P E) : List (Event P E) → State A P E → Prop where
  | start : Runs s [] s
  | next {xs u event t} : Runs s xs u → Call u event t → Runs s (xs ++ [event]) t

def Event.created : Event P E → List (Issued P E)
  | .issue x => [x]
  | _ => []

def Event.returned : Event P E → List (Issued P E)
  | .poll items _ => items
  | _ => []

private theorem issued {s t : State A P E} {c p e r i}
    (call : s.issue c p e r = .ok (i, t)) :
    i = s.next_effect ∧ t = { s with
      outstanding := s.outstanding.insert i (some ⟨c, r⟩)
      issued := s.issued.push ⟨i, p, e⟩
      next_effect := s.next_effect + 1 } ∧
    t.next_effect.toNat = s.next_effect.toNat + 1 := by
  by_cases fits : s.next_effect.toNat + 1 < 2^64
  · obtain ⟨eq, inc⟩ := issue_exact s c p e r fits
    rw [eq] at call
    cases call
    exact ⟨rfl, rfl, inc⟩
  · unfold EffectTable.issue Lib.increment at call
    rw [ite_eq_right fits] at call
    contradiction

private theorem arrived {s t : State A P E} {i a}
    (call : s.arrive Router.removeEntry i = .ok (a, t)) :
    t = { s with outstanding := s.outstanding.erase i } := by
  unfold EffectTable.arrive Router.removeEntry at call
  cases h : s.outstanding[i]? with
  | none => rw [h] at call; cases call; rfl
  | some entry => rw [h] at call; cases entry <;> cases call <;> rfl

private theorem withdrawn {s t : State A P E} {i release}
    (call : s.orphan i = .ok (release, t)) :
    t.issued = s.issued ∧ t.next_effect = s.next_effect ∧ t.next_round = s.next_round ∧
    ∀ j, t.outstanding[j]? = if i = j then s.outstanding[j]?.map (fun _ => none)
      else s.outstanding[j]? := by
  cases h : s.outstanding[i]? with
  | none =>
    rw [orphan_missing s i h] at call
    cases call
    refine ⟨rfl, rfl, rfl, fun j => ?_⟩
    split <;> simp_all
  | some entry =>
    cases entry
    case' none => rw [(orphan_repeated s i h).1] at call
    case' some w => rw [orphan_open s i w h] at call
    all_goals
      cases call
      refine ⟨rfl, rfl, rfl, fun j => ?_⟩
      simp only [Std.HashMap.getElem?_insert, beq_iff_eq]
      split <;> simp_all

private theorem numbered {s t : State A P E} {O : Type} {o : O} {r}
    (call : s.number_round o = .ok (r, t)) :
    t = { s with next_round := s.next_round + 1 } ∧
      t.next_round.toNat = s.next_round.toNat + 1 := by
  by_cases fits : s.next_round.toNat + 1 < 2^64
  · rw [(round_exact s o fits).1] at call
    cases call
    exact ⟨rfl, (round_exact s o fits).2⟩
  · unfold EffectTable.number_round Lib.increment at call
    rw [ite_eq_right fits] at call
    contradiction

private theorem balance {s t : State A P E} {event : Event P E} (call : Call s event t) :
    event.returned ++ t.issued.toList = s.issued.toList ++ event.created := by
  cases call with
  | issue h => rw [(issued h).2.1]; simp [Event.returned, Event.created]
  | answer h => rw [arrived h]; simp [Event.returned, Event.created]
  | withdraw h => rw [(withdrawn h).1]; simp [Event.returned, Event.created]
  | teardown h => rw [orphan_all_spec] at h; cases h; simp [Event.returned, Event.created]
  | poll h => rw [take_step_exact] at h; cases h; rfl
  | round h => rw [(numbered h).1]; simp [Event.returned, Event.created]

/-- Concatenating every poll's output and the undrained tail recovers
    the exact issued records, in order, even across teardown. -/
theorem issue_conservation {s t : State A P E} {xs : List (Event P E)} (run : Runs s xs t) :
    xs.flatMap Event.returned ++ t.issued.toList = s.issued.toList ++ xs.flatMap Event.created := by
  induction run with
  | start => simp
  | next _ h ih =>
    simp only [List.flatMap_append, List.flatMap_singleton, List.append_assoc, balance h]
    rw [← List.append_assoc, ih, List.append_assoc]

private theorem sequence_step {s t : State A P E} {event : Event P E} (call : Call s event t) :
    (event.created.map fun x => x.id.toNat) =
      (List.range' s.next_effect.toNat event.created.length) ∧
    t.next_effect.toNat = s.next_effect.toNat + event.created.length := by
  cases call with
  | issue h =>
    obtain ⟨id, _, inc⟩ := issued h
    subst id
    exact ⟨rfl, inc⟩
  | answer h => rw [arrived h]; exact ⟨rfl, rfl⟩
  | withdraw h => rw [(withdrawn h).2.1]; exact ⟨rfl, rfl⟩
  | teardown h => rw [orphan_all_spec] at h; cases h; exact ⟨rfl, rfl⟩
  | poll h => rw [take_step_exact] at h; cases h; exact ⟨rfl, rfl⟩
  | round h => rw [(numbered h).1]; exact ⟨rfl, rfl⟩

def Event.rounds : Event P E → Nat
  | .round => 1
  | _ => 0

private theorem round_step {s t : State A P E} {event : Event P E} (call : Call s event t) :
    t.next_round.toNat = s.next_round.toNat + event.rounds := by
  cases call with
  | issue h => rw [(issued h).2.1]; rfl
  | answer h => rw [arrived h]; rfl
  | withdraw h => rw [(withdrawn h).2.2.1]; rfl
  | teardown h => rw [orphan_all_spec] at h; cases h; rfl
  | poll h => rw [take_step_exact] at h; cases h; rfl
  | round h => exact (numbered h).2

theorem counters {s t : State A P E} {xs : List (Event P E)} (run : Runs s xs t) :
    t.next_effect.toNat = s.next_effect.toNat + (xs.flatMap Event.created).length ∧
    t.next_round.toNat = s.next_round.toNat + (xs.map Event.rounds).sum := by
  induction run with
  | start => exact ⟨rfl, rfl⟩
  | next _ h ih =>
    rw [(sequence_step h).2, round_step h, ih.1, ih.2]
    simp [Nat.add_assoc]

/-- The caller sees consecutive IDs across polls, including effects
    withdrawn or answered before the next poll. -/
theorem ordered_ids {s t : State A P E} {xs : List (Event P E)} (run : Runs s xs t)
    (empty : s.issued = #[]) :
    ((xs.flatMap Event.returned ++ t.issued.toList).map fun x => x.id.toNat) =
      List.range' s.next_effect.toNat (t.next_effect.toNat - s.next_effect.toNat) := by
  rw [issue_conservation run, empty, Array.toList_empty, List.nil_append]
  suffices aux : ((xs.flatMap Event.created).map fun x => x.id.toNat) =
      List.range' s.next_effect.toNat (xs.flatMap Event.created).length ∧
      t.next_effect.toNat = s.next_effect.toNat + (xs.flatMap Event.created).length by
    rw [aux.2, Nat.add_sub_cancel_left, aux.1]
  induction run with
  | start => exact ⟨rfl, rfl⟩
  | next _ call ih =>
    obtain ⟨seq, counter⟩ := sequence_step call
    simp only [List.flatMap_append, List.flatMap_singleton, List.length_append, List.map_append,
      ih.1, seq, counter, ih.2, List.range'_append_1, Nat.add_assoc, and_self]

def Event.pays (i : UInt64) : Event P E → Bool
  | .answer j => j == i
  | _ => false

def Event.cancels (i : UInt64) : Event P E → Bool
  | .withdraw j => j == i
  | .teardown => true
  | _ => false

private theorem update {s t : State A P E} {event : Event P E} (call : Call s event t)
    (i : UInt64) (old : i.toNat < s.next_effect.toNat) :
    t.outstanding[i]? = if event.pays i then none else
      if event.cancels i then s.outstanding[i]?.map (fun _ => none) else s.outstanding[i]? := by
  cases call with
  | issue h =>
    have ne : s.next_effect ≠ i := fun eq => by rw [eq] at old; omega
    rw [(issued h).2.1, (issued h).1]
    simp [Event.pays, Event.cancels, Std.HashMap.getElem?_insert, ne]
  | answer h =>
    rw [arrived h]
    simp [Event.pays, Event.cancels, Std.HashMap.getElem?_erase]
  | withdraw h => simp [(withdrawn h).2.2.2, Event.pays, Event.cancels]
  | teardown h =>
    rw [orphan_all_spec] at h
    cases h
    simp only [Event.pays, Event.cancels, orphaned_lookup, Std.HashMap.mem_iff_isSome_getElem?]
    cases s.outstanding[i]? <;> rfl
  | poll h => rw [take_step_exact] at h; cases h; rfl
  | round h => rw [(numbered h).1]; rfl

private theorem lifetime {s t : State A P E} {xs : List (Event P E)}
    (run : Runs s xs t) (i : UInt64) (old : i.toNat < s.next_effect.toNat) :
    i.toNat < t.next_effect.toNat ∧
    t.outstanding[i]? = if xs.any (Event.pays i) then none else
      if xs.any (Event.cancels i) then s.outstanding[i]?.map (fun _ => none)
      else s.outstanding[i]? := by
  induction run with
  | start => exact ⟨old, rfl⟩
  | next _ call ih =>
    refine ⟨by rw [(sequence_step call).2]; exact Nat.lt_add_right _ ih.1, ?_⟩
    rw [update call i ih.1, ih.2]
    simp only [List.any_append, List.any_cons, List.any_nil, Bool.or_false, Bool.or_eq_true]
    cases s.outstanding[i]? <;> simp <;> grind

private theorem entry_after_issue {s u t : State A P E} {xs : List (Event P E)} {c p e r i}
    (issue : s.issue c p e r = .ok (i, u)) (run : Runs u xs t) :
    t.outstanding[i]? = if xs.any (Event.pays i) then none else
      if xs.any (Event.cancels i) then some none else some (some ⟨c, r⟩) := by
  obtain ⟨id, table, inc⟩ := issued issue
  have old : i.toNat < u.next_effect.toNat := by rw [inc, id]; omega
  have key := (lifetime run i old).2
  rw [table] at key
  simpa using key

/-- An answer can resume only the original chain with its original
    continuation. A prior answer wins over withdrawal, even when other
    effects have since been issued, canceled or answered. -/
theorem reply_after_issue {s u t : State A P E} {xs : List (Event P E)} {c p e r i}
    (issue : s.issue c p e r = .ok (i, u)) (run : Runs u xs t) :
    t.arrive Router.removeEntry i =
      .ok ((if xs.any (Event.pays i) then .Unknown else
              if xs.any (Event.cancels i) then .Orphaned else .Awaited ⟨c, r⟩),
           { t with outstanding := t.outstanding.erase i }) := by
  unfold EffectTable.arrive Router.removeEntry
  rw [entry_after_issue issue run]
  split <;> first | rfl | split <;> rfl

/-- A call ID cannot acquire a different tool's file access. Neither a
    withdrawn nor an answered call can grant access again. -/
theorem access_after_issue {s u t : State A P E} {xs : List (Event P E)} {c p e r i}
    (issue : s.issue c p e r = .ok (i, u)) (run : Runs u xs t) :
    t.asking i = .ok (if xs.any (Event.pays i) then .NotACall else
      if xs.any (Event.cancels i) then .Orphaned else
      match r with
      | .ToolCall tool => .Awaited c tool.access tool.changes_files
      | _ => .NotACall) := by
  rw [asking_exact, entry_after_issue issue run]
  cases xs.any (Event.pays i) <;> cases xs.any (Event.cancels i) <;> cases r <;> rfl

/-- After the scheduler removes an allocated ID, any successful calls
    made while handling the answer leave that ID absent. -/
theorem paid_stays_absent {s t : State A P E} {xs : List (Event P E)} {i : UInt64}
    (old : i.toNat < s.next_effect.toNat)
    (run : Runs { s with outstanding := s.outstanding.erase i } xs t) :
    t.outstanding[i]? = none := by
  rw [(lifetime run i old).2]
  simp

/-- An ID is owed if it was issued with no matching answer after that
    issue. A stray answer before issuance cannot satisfy this condition. -/
def Unpaid (xs : List (Event P E)) (i : UInt64) : Prop :=
  ∃ before item after, xs = before ++ Event.issue item :: after ∧ item.id = i ∧
    Event.answer i ∉ after

private theorem unpaid_next (xs : List (Event P E)) (event : Event P E) (i : UInt64) :
    Unpaid (xs ++ [event]) i ↔
      (∃ item, event = .issue item ∧ item.id = i) ∨
      (Unpaid xs i ∧ event ≠ .answer i) := by
  constructor
  · rintro ⟨before, item, after, eq, id, owed⟩
    rw [← List.reverse_reverse after] at eq owed
    cases rev : after.reverse with
    | nil =>
      rw [rev, List.reverse_nil] at eq
      exact .inl ⟨item, (List.append_singleton_inj.mp eq).2, id⟩
    | cons last rest =>
      rw [rev, List.reverse_cons] at eq owed
      rw [← List.cons_append, ← List.append_assoc, List.append_singleton_inj] at eq
      obtain ⟨head, rfl⟩ := eq
      simp at owed
      exact .inr ⟨⟨before, item, rest.reverse, head, id, by simpa using owed.1⟩, Ne.symm owed.2⟩
  · rintro (⟨item, rfl, id⟩ | ⟨⟨before, item, after, rfl, id, owed⟩, ne⟩)
    · exact ⟨xs, item, [], rfl, id, by simp⟩
    · exact ⟨before, item, after ++ [event], by simp, id, by simp [owed, Ne.symm ne]⟩

/-- Any sequence of extracted calls starting with an empty map contains
    exactly the IDs the caller still owes, including all orphans. -/
theorem outstanding_exact {s t : State A P E} {xs : List (Event P E)}
    (run : Runs s xs t) (empty : s.outstanding = ∅) (i : UInt64) :
    i ∈ t.outstanding ↔ Unpaid xs i := by
  induction run with
  | start => simp [empty, Unpaid]
  | @next xs u event t _ call ih =>
    rw [unpaid_next, ← ih]
    cases call with
    | issue h =>
      rw [(issued h).2.1]
      simp [Std.HashMap.mem_insert]
    | answer h =>
      rw [arrived h]
      simp [Std.HashMap.mem_erase, and_comm]
    | withdraw h =>
      simp only [Std.HashMap.mem_iff_isSome_getElem?, (withdrawn h).2.2.2]
      split <;> simp
    | teardown h =>
      rw [orphan_all_spec] at h
      cases h
      rw [Std.HashMap.mem_iff_isSome_getElem?]
      simp only [orphaned_lookup]
      split <;> simp_all
    | poll h => rw [take_step_exact] at h; cases h; simp
    | round h => rw [(numbered h).1]; simp

/-- The scheduler's completion test succeeds exactly when every issue is
    followed by an answer. Withdrawals and empty polls pay no debt. -/
theorem completion_iff {s t : State A P E} {xs : List (Event P E)}
    (run : Runs s xs t) (empty : s.outstanding = ∅) :
    t.all_answered = .ok true ↔
      ∀ before item after, xs = before ++ Event.issue item :: after →
        Event.answer item.id ∈ after := by
  rw [all_answered_iff]
  constructor
  · intro none before item after eq
    apply Classical.byContradiction
    intro absent
    exact none item.id ((outstanding_exact run empty _).mpr ⟨before, item, after, eq, rfl, absent⟩)
  · intro paid i mem
    obtain ⟨before, item, after, eq, rfl, absent⟩ := (outstanding_exact run empty i).mp mem
    exact absent (paid before item after eq)

/- An answered orphan may remain in the raw report queue until the next
    poll. In that case it is absent from the outstanding map. -/
private structure Sound (s : State A P E) : Prop where
  allocated : ∀ i ∈ s.outstanding, i.toNat < s.next_effect.toNat
  unique : s.withdrawn.toList.Nodup
  retired : ∀ i ∈ s.withdrawn, i.toNat < s.next_effect.toNat ∧ (s.outstanding[i]?).join = none

private theorem Sound.next {s t : State A P E} {event : Event P E} (valid : Sound s)
    (call : Call s event t) : Sound t := by
  cases call with
  | issue h =>
    obtain ⟨id, table, inc⟩ := issued h
    subst t
    subst id
    refine ⟨?_, valid.unique, ?_⟩
    · intro j mem
      simp only [Std.HashMap.mem_insert, beq_iff_eq] at mem
      rw [show (s.next_effect + 1).toNat = _ from inc]
      rcases mem with rfl | key
      · omega
      · exact Nat.lt_succ_of_lt (valid.allocated j key)
    · intro j queued
      obtain ⟨lt, gone⟩ := valid.retired j queued
      have ne : s.next_effect ≠ j := by intro eq; rw [eq] at lt; omega
      refine ⟨Nat.lt_of_lt_of_le (Nat.lt_succ_of_lt lt) (Nat.le_of_eq inc.symm), ?_⟩
      simp [Std.HashMap.getElem?_insert, ne, gone]
  | answer h =>
    rw [arrived h]
    refine ⟨?_, valid.unique, ?_⟩
    · intro j mem
      exact valid.allocated j (Std.HashMap.mem_erase.mp mem).2
    · intro j queued
      obtain ⟨lt, gone⟩ := valid.retired j queued
      refine ⟨lt, ?_⟩
      simp only [Std.HashMap.getElem?_erase]
      split <;> simp [gone]
  | @withdraw _ i _ h =>
    cases key : s.outstanding[i]? with
    | none => rw [orphan_missing s i key] at h; cases h; exact valid
    | some entry =>
      have lt := valid.allocated i (Std.HashMap.mem_iff_isSome_getElem?.mpr (by simp [key]))
      have alloc : ∀ j ∈ s.outstanding.insert i none, j.toNat < s.next_effect.toNat := by
        intro j mem
        simp only [Std.HashMap.mem_insert, beq_iff_eq] at mem
        rcases mem with rfl | old
        · exact lt
        · exact valid.allocated j old
      have retired : ∀ j ∈ s.withdrawn, j.toNat < s.next_effect.toNat ∧
          ((s.outstanding.insert i none)[j]?).join = none := by
        intro j queued
        obtain ⟨bound, gone⟩ := valid.retired j queued
        refine ⟨bound, ?_⟩
        rw [Std.HashMap.getElem?_insert]
        split <;> simp [gone]
      cases entry with
      | none =>
        rw [(orphan_repeated s i key).1] at h
        cases h
        exact ⟨alloc, valid.unique, retired⟩
      | some w =>
        have absent : i ∉ s.withdrawn := by
          intro queued
          have gone := (valid.retired i queued).2
          simp [key] at gone
        rw [orphan_open s i w key] at h
        cases h
        refine ⟨alloc, ?_, ?_⟩
        · simp [List.nodup_append, valid.unique]
          exact fun _ mem eq => absent (eq ▸ mem)
        · intro j queued
          simp only [Array.mem_push] at queued
          rcases queued with old | rfl
          · exact retired j old
          · exact ⟨lt, by simp⟩
  | teardown h =>
    rw [orphan_all_spec] at h
    cases h
    refine ⟨?_, by simp [Std.HashMap.nodup_keys], ?_⟩
    · intro i mem
      apply valid.allocated i
      rw [Std.HashMap.mem_iff_isSome_getElem?] at mem
      simp only [orphaned_lookup] at mem
      split at mem <;> simp_all
    · intro i queued
      refine ⟨valid.allocated i (by simpa using queued), ?_⟩
      simp only [orphaned_lookup]
      split <;> rfl
  | poll h =>
    rw [take_step_exact] at h
    cases h
    exact ⟨valid.allocated, by simp, by simp⟩
  | round h => rw [(numbered h).1]; exact ⟨valid.allocated, valid.unique, valid.retired⟩

/-- A poll after arbitrary successful operations lists each withdrawal
    at most once in order. Every reported ID still needs a reply, and its
    reply is discarded even if the effect was issued in this same step. -/
theorem withdrawal_report {s t : State A P E} {xs : List (Event P E)}
    (run : Runs s xs t) (empty : s.outstanding = ∅) (clear : s.withdrawn = #[]) :
    ∃ issued ids next, t.take_step = .ok ((issued, ids), next) ∧
      ids.toList.Pairwise (· < ·) ∧
      ∀ i ∈ ids, Unpaid xs i ∧
        next.arrive Router.removeEntry i =
          .ok (.Orphaned, { next with outstanding := next.outstanding.erase i }) := by
  have valid : Sound t := by
    induction run with
    | start => exact ⟨by simp [empty], by simp [clear], by simp [clear]⟩
    | next _ call ih => exact ih.next call
  refine ⟨_, _, _, take_step_exact t, ?_, ?_⟩
  · rw [List.toList_toArray]
    have once : (report t).Nodup :=
      (List.mergeSort_perm _ _).nodup_iff.mpr (List.Pairwise.filter _ valid.unique)
    exact ((report_sorted t).and once).imp fun h => UInt64.lt_of_le_of_ne h.1 h.2
  · intro i listed
    rw [List.mem_toArray, reported_iff] at listed
    refine ⟨(outstanding_exact run empty i).mp listed.2, ?_⟩
    have gone := (valid.retired i listed.1).2
    have owed := Std.HashMap.mem_iff_isSome_getElem?.mp listed.2
    have key : t.outstanding[i]? = some none := by
      cases eq : t.outstanding[i]? with
      | none => simp [eq] at owed
      | some entry => rw [eq] at gone; exact congrArg some gone
    simp only [EffectTable.arrive, Router.removeEntry, key]
    rfl

/-- A call can retain or remove existing continuations. Only an issue can
    create a live one, and only at the ID just issued. -/
theorem live_source {s t : State A P E} {event : Event P E} (call : Call s event t)
    {i w} (held : t.outstanding[i]? = some (some w)) :
    s.outstanding[i]? = some (some w) ∨ i ∈ event.created.map Issued.id := by
  cases call with
  | issue h =>
    rw [(issued h).2.1] at held
    simp only [Std.HashMap.getElem?_insert, beq_iff_eq] at held
    split at held
    · right; simp [Event.created, *]
    · exact .inl held
  | answer h =>
    rw [arrived h] at held
    simp only [Std.HashMap.getElem?_erase] at held
    split at held <;> simp_all
  | withdraw h =>
    rw [(withdrawn h).2.2.2] at held
    split at held
    · cases h' : s.outstanding[i]? <;> simp [h'] at held
    · exact .inl held
  | teardown h =>
    rw [orphan_all_spec] at h
    cases h
    simp only [orphaned_lookup] at held
    split at held <;> cases held
  | poll h => rw [take_step_exact] at h; cases h; exact .inl held
  | round h => rw [(numbered h).1] at held; exact .inl held

theorem render_not_created {s t : State A P E} {c p e r j}
    (issue : s.issue c p e r = .ok (j, t)) (other : ∀ x, r ≠ .Render x)
    {i : UInt64} {chain : UInt32} {binding : A} (held : t.outstanding[i]? = some (some ⟨chain, .Render binding⟩)) :
    s.outstanding[i]? = some (some ⟨chain, .Render binding⟩) := by
  rw [(issued issue).2.1] at held
  simp only [Std.HashMap.getElem?_insert] at held
  split at held
  · cases held; exact False.elim (other _ rfl)
  · exact held

/-- An accepted answer has a live source, and removes exactly that slot. -/
theorem receipt {s t : State A P E} {i w}
    (reply : s.arrive Router.removeEntry i = .ok (.Awaited w, t)) :
    s.outstanding[i]? = some (some w) ∧
      t.outstanding = s.outstanding.erase i := by
  refine ⟨?_, by rw [arrived reply]⟩
  unfold EffectTable.arrive Router.removeEntry at reply
  cases h : s.outstanding[i]? with
  | none => rw [h] at reply; cases reply
  | some x =>
    rw [h] at reply
    cases x <;> cases reply
    rfl

end Runvil.History
