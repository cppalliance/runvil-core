import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.chain.Arena
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.RequestFile
import Runvil.«crates-engine».«runvil-engine-types».src.emitter.Record

/-! Run-wide counter capacity. The table history and successful grants use
    the extracted methods. The link between them and the placement of
    number_round at the two call sites are hypotheses about the driver. -/
namespace Runvil.Capacity
open Extracted History ChainCapacity
open Emitter (TaskId Provenance EventBuffer)
open Emitter.Limit (emitted run implements_limit)

variable {A E V : Type} {s t : State A Provenance E} {xs : List (Event Provenance E)}

/-- Successful ordinary allocations in lock order. Each key is either
    published as an event or spent issuing exactly one effect. Refusals
    do not extend this prefix. No history is kept by the Engine. -/
inductive Grants : EventBuffer V → List TaskId → List Provenance → Prop where
  | stop {b} : Grants b [] []
  | report {b b' u ts p ps} :
      (Emitter.Stamps.mk b false).grant u [0] = (.Issued p, ⟨b', false⟩) →
      Grants b' ts ps → Grants b (u :: ts) ps
  | issue {b b' u ts p ps} :
      (Emitter.Stamps.mk b false).grant u [0] = (.Issued p, ⟨b', false⟩) →
      Grants b' ts ps → Grants b (u :: ts) (p :: ps)

theorem grant_trace {b : EventBuffer V} {ts : List TaskId} {ps : List Provenance}
    (h : Grants b ts ps) :
    (emitted ⟨b, false⟩ ts).exhausted = none ∧
      ps.Sublist (emitted ⟨b, false⟩ ts).keys := by
  induction h with
  | stop => exact ⟨rfl, .slnil⟩
  | report grant _ ih =>
    rw [emitted, grant]
    exact ⟨ih.1, .cons _ ih.2⟩
  | issue grant _ ih =>
    rw [emitted, grant]
    exact ⟨ih.1, .cons_cons _ ih.2⟩

private theorem key_count (b : EventBuffer V) (ts : List TaskId)
    (ok : (run b ts).exhausted = none) : (run b ts).keys.length = ts.length := by
  induction ts generalizing b with
  | nil => rfl
  | cons u us ih =>
    rw [run] at ok ⊢
    split at ok <;> rename_i h
    · rw [ite_eq_left h]
      exact congrArg Nat.succ (ih _ ok)
    · contradiction

/-- A successful prefix of ordinary grants, including those spent on
    events. The terminal failure stamp never authorizes an effect.
    The history uses a distinct grant in issue order for each effect. -/
structure Backed (a : Arena) (b : EventBuffer V) (ts : List TaskId)
    (xs : List (Event Provenance E)) : Prop where
  arena : Reachable a
  owned : ts ⊆ a.chains
  grants : Grants b ts ((xs.flatMap Event.created).map Issued.provenance)

variable {a : Arena} {b : EventBuffer V} {ts : List TaskId}

theorem effect_bound (history : Runs s xs t) (zero : s.next_effect = 0)
    (funded : Backed a b ts xs) : t.next_effect.toNat ≤ (2^32 - 1)^2 := by
  obtain ⟨ok, sub⟩ := grant_trace funded.grants
  have n := sub.length_le
  have bound := grants_bound funded.arena b ts funded.owned ok
  rw [implements_limit] at ok
  rw [List.length_map, implements_limit, key_count _ _ ok] at n
  rw [(counters history).1, zero, UInt64.toNat_zero, Nat.zero_add]
  exact Nat.le_trans n bound

/-- Counting abstraction of the two dispatch sites. A numbered successful
    request spends its own issue. A Render answer that cannot get a stamp
    can still number one round against its earlier Render issue. A direct
    dispatch can have one unpaired round in flight or refused at closure.
    The indices count unspent Render issues and the remaining allowance. -/
inductive Dispatch : List (Event Provenance E) → Nat → Nat → Prop where
  | start : Dispatch [] 0 1
  | passive {xs n k e} : Dispatch xs n k → e.created = [] → e.rounds = 0 →
      Dispatch (xs ++ [e]) n k
  | issue {xs n k item} : Dispatch xs n k → Dispatch (xs ++ [.issue item]) n k
  | render {xs n k item} : Dispatch xs n k → Dispatch (xs ++ [.issue item]) (n+1) k
  | model {xs n k item} : Dispatch xs n k → Dispatch (xs ++ [.round, .issue item]) n k
  | resumed {xs n k} : Dispatch xs (n+1) k → Dispatch (xs ++ [.round]) n k
  | direct {xs n} : Dispatch xs n 1 → Dispatch (xs ++ [.round]) n 0

theorem round_accounting {n k : Nat} (d : Dispatch xs n k) :
    (xs.map Event.rounds).sum + n + k ≤ (xs.flatMap Event.created).length + 1 := by
  induction d with
  | start => simp
  | passive _ noIssue noRound => simp [noIssue, noRound, -List.length_flatMap] <;> omega
  | _ => simp [Event.rounds, Event.created, -List.length_flatMap] <;> omega

theorem round_bound {n k : Nat} (history : Runs s xs t)
    (start : s.next_effect = 0) (zero : s.next_round = 0)
    (funded : Backed a b ts xs) (d : Dispatch xs n k) :
    t.next_round.toNat ≤ (2^32 - 1)^2 + 1 := by
  have h := effect_bound history start funded
  rw [(counters history).1, start, UInt64.toNat_zero, Nat.zero_add] at h
  rw [(counters history).2, zero, UInt64.toNat_zero, Nat.zero_add]
  have := round_accounting d
  omega

/-- There cannot be a first arithmetic failure in either extracted
    operation following a prefix with this accounting. No space premise
    on the next u64 increment is needed. -/
theorem next_ids {O : Type} {n k : Nat} (history : Runs s xs t)
    (start : s.next_effect = 0) (zero : s.next_round = 0)
    (funded : Backed a b ts xs) (d : Dispatch xs n k)
    (chain : UInt32) (p : Provenance) (e : E) (resume : Continuation A) (origin : O) :
    (∃ u, t.issue chain p e resume = .ok (t.next_effect, u) ∧
        u.next_effect.toNat = t.next_effect.toNat + 1) ∧
    (∃ u, t.number_round origin = .ok (⟨t.next_round, origin⟩, u) ∧
        u.next_round.toNat = t.next_round.toNat + 1) := by
  have effects := effect_bound history start funded
  have rounds := round_bound history start zero funded d
  obtain ⟨issue, inc⟩ := issue_exact t chain p e resume (by omega)
  obtain ⟨number, step⟩ := round_exact t origin (by omega)
  exact ⟨⟨_, issue, inc⟩, ⟨_, number, step⟩⟩

/-- Compose the extracted sink and scheduler on the next call. The
    context projection supplies this chain's actual stamp result. No
    refusal (including a Limit carrying a failure key) reaches the table. -/
theorem handoff {Op S Err : Type} (r : FileRequest.State A Provenance Op S Err)
    (chain : UInt32) (effect : FileRequest.Effect A Op) (resume : Continuation A)
    (sink : Emitter.Record.Sink) (task : TaskId)
    (ctx : (r.rest.chains chain).ctx = (Emitter.Record.stampEffect ⟨sink, task⟩ []).1)
    {init : State A Provenance (FileRequest.Effect A Op)}
    {events : List (Event Provenance (FileRequest.Effect A Op))}
    (history : Runs init events r.effects) (zero : init.next_effect = 0)
    (funded : Backed a b ts events) :
    FileRequest.issue r chain effect resume =
      match (sink.stamps.grant task sink.root).1 with
      | .Issued p =>
        let i := r.effects.next_effect
        .ok (some i, { r with effects := { r.effects with
          next_effect := i + 1
          issued := r.effects.issued.push ⟨i, p, effect⟩
          outstanding := r.effects.outstanding.insert i (some ⟨chain, resume⟩) } })
      | .Limit _ | .Closed => .ok (none, r) := by
  have bound := effect_bound history zero funded
  rw [Emitter.Record.stamp_result] at ctx
  cases h : (sink.stamps.grant task sink.root).1 <;> rw [h] at ctx
  · exact FileRequest.issue_accepted r chain effect resume _ ctx (by omega)
  · exact FileRequest.issue_refused r chain effect resume ctx
  · exact FileRequest.issue_refused r chain effect resume ctx

end Runvil.Capacity
