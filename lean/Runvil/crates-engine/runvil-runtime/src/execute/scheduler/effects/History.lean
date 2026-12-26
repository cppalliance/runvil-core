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
    t.issued = s.issued ∧ t.next_effect = s.next_effect ∧
    ∀ j, t.outstanding[j]? = if i = j then s.outstanding[j]?.map (fun _ => none)
      else s.outstanding[j]? := by
  cases h : s.outstanding[i]? with
  | none =>
    rw [orphan_missing s i h] at call
    cases call
    refine ⟨rfl, rfl, fun j => ?_⟩
    split <;> simp_all
  | some entry =>
    cases entry
    case' none => rw [(orphan_repeated s i h).1] at call
    case' some w => rw [orphan_open s i w h] at call
    all_goals
      cases call
      refine ⟨rfl, rfl, fun j => ?_⟩
      simp only [Std.HashMap.getElem?_insert, beq_iff_eq]
      split <;> simp_all

private theorem numbered {s t : State A P E} {O : Type} {o : O} {r}
    (call : s.number_round o = .ok (r, t)) :
    t = { s with next_round := s.next_round + 1 } := by
  by_cases fits : s.next_round.toNat + 1 < 2^64
  · rw [(round_exact s o fits).1] at call
    cases call
    rfl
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
  | round h => rw [numbered h]; simp [Event.returned, Event.created]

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
  | round h => rw [numbered h]; exact ⟨rfl, rfl⟩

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
  | withdraw h => simp [(withdrawn h).2.2, Event.pays, Event.cancels]
  | teardown h =>
    rw [orphan_all_spec] at h
    cases h
    simp only [Event.pays, Event.cancels, orphaned_lookup, Std.HashMap.mem_iff_isSome_getElem?]
    cases s.outstanding[i]? <;> rfl
  | poll h => rw [take_step_exact] at h; cases h; rfl
  | round h => rw [numbered h]; rfl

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
      | .ToolCall tool => .Awaited c tool.access
      | _ => .NotACall) := by
  rw [asking_exact, entry_after_issue issue run]
  cases xs.any (Event.pays i) <;> cases xs.any (Event.cancels i) <;> cases r <;> rfl

end Runvil.History
