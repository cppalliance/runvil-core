import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.RoundGuard

/-! Effect provenance at the run boundary. Account for all successful
    grants in lock order, including the final failure grant and ordinary
    reports between two writes. No separate ledger is stored by Rust. -/
namespace Runvil.EffectSources
open Emitter ChainCapacity History Extracted

variable {a : Arena}

/-- Non-effect keys. An ordinary report can keep its grant even if its
    publisher later fails. The terminal failure belongs here even when
    an effect writer triggered it. -/
def reserved (s : Sink) : List (Attempt a) → List Provenance
  | [] => []
  | op :: ops =>
    let (decision, next) := s.grant (owner op) [0]
    let tail := reserved next ops
    match decision, op with
    | .Limit p, _ | .Issued p, .other _ => p :: tail
    | _, _ => tail

theorem partition (s : Sink) (ops : List (Attempt a)) :
    (writes s ops ++ reserved s ops).Perm (Limit.emitted s (ops.map owner)).keys := by
  induction ops generalizing s with
  | nil => exact .nil
  | cons op ops ih =>
    rw [writes, Record.stamp_result, reserved, List.map_cons, Limit.emitted]
    cases g : s.grant (owner op) [0] with
    | mk grant next =>
      cases grant with
      | Closed =>
        cases op with
        | other => exact ih next
        | write site => cases site <;> exact ih next
      | Limit p =>
        have move := List.perm_middle.trans ((ih next).cons p)
        cases op with
        | other => exact move
        | write site => cases site <;> exact move
      | Issued p =>
        cases op with
        | other => exact List.perm_middle.trans ((ih next).cons p)
        | write site => cases site <;> exact (ih next).cons p

/-- Every provenance returned to a caller or still waiting in the
    output queue is distinct from every other such key, every report
    grant and the final failure key, including across polls and teardown.
    Requires the writer correspondence for this table history. -/
theorem boundary {A E : Type} {b : Buffer} {ops : List (Attempt a)}
    {xs : List (History.Event Provenance E)} {t : History.State A Provenance E}
    (link : Linked b ops xs) (history : Runs Registration.empty xs t) :
    (((xs.flatMap History.Event.returned ++ t.issued.toList).map Issued.provenance) ++
      reserved ⟨b, false⟩ ops).Nodup := by
  rw [issue_conservation history]
  change ((([] ++ xs.flatMap History.Event.created).map Issued.provenance) ++ _).Nodup
  exact (List.Sublist.append_right link _).nodup
    ((partition ⟨b, false⟩ ops).nodup_iff.mpr (Limit.no_duplicate_stamps b _))

variable {A E : Type}
abbrev Table (A E : Type) := History.State A Provenance E
abbrev Log (E : Type) := List (History.Event Provenance E)

/-- Completed calls of one scheduler, serialized in the sink's grant
    order. Polls, replies, withdrawals, round numbering and teardown are
    actual table calls. An ordinary report can intervene between any two
    stamp attempts. Effect writers take their key from stampEffect.
    The sequence map is the only part of the sink carried forward here.
    Assumes stable chain indices into a common arena and no other writers. -/
inductive Serial (a : Arena) : Sink → Table A E → List (Attempt a) → Log E → Table A E → Prop where
  | stop : Serial a s t [] [] t
  | passive : Call t e u → e.created = [] → Serial a s u ops xs v →
      Serial a s t ops (e :: xs) v
  | report : Serial a (s.grant task [0]).2 t ops xs v →
      Serial a s t (.other task :: ops) xs v
  | refused {site : Site} {i : Fin a.chains.length} :
      (Record.stampEffect ⟨⟨s, [0], "", 0⟩, a.chains[i]⟩ []).1 = none →
      Serial a (s.grant a.chains[i] [0]).2 t ops xs v →
      Serial a s t (.write site i :: ops) xs v
  | issue {site : Site} {i : Fin a.chains.length} {t : Table A E} {id : UInt64} :
      (Record.stampEffect ⟨⟨s, [0], "", 0⟩, a.chains[i]⟩ []).1 = some key →
      t.issue i.val.toUInt32 key payload resume = .ok (id, u) →
      Serial a (s.grant a.chains[i] [0]).2 u ops xs v →
      Serial a s t (.write site i :: ops) (.issue ⟨id, key, payload⟩ :: xs) v

variable {s : Sink} {t v : Table A E} {ops : List (Attempt a)} {xs : Log E}

/-- No key can be dropped or duplicated between ordinary stamp issuance
    and the effect table at a completed call boundary. -/
theorem exact_writers (run : Serial a s t ops xs v) :
    (xs.flatMap History.Event.created).map Issued.provenance = writes s ops := by
  induction run with
  | stop => rfl
  | passive _ silent _ ih => simpa [silent] using ih
  | report _ ih => exact ih
  | refused denied _ ih =>
    rw [writes]
    simp only [owner, denied]
    cases ‹Site› <;> exact ih
  | issue stamp _ _ ih =>
    rw [writes]
    simp only [owner, stamp, List.flatMap_cons, History.Event.created, List.singleton_append,
      List.map_cons, ih]
    cases ‹Site› <;> rfl

private theorem prepend {u : Table A E} {e : History.Event Provenance E}
    (first : Call t e u) (rest : Runs u xs v) : Runs t (e :: xs) v := by
  induction rest with
  | start => exact .next .start first
  | next _ step ih => exact .next ih step

theorem serial_history (run : Serial a s t ops xs v) : Runs t xs v := by
  induction run with
  | stop => exact .start
  | passive call _ _ ih => exact prepend call ih
  | report _ ih | refused _ _ ih => exact ih
  | issue _ call _ ih => exact prepend (.issue call) ih

/-- At a completed boundary the polled and pending effects together
    account for precisely the successful effect grants in lock order.
    Report grants (including failure) are disjoint, and there is still
    room for another effect id regardless of reply or cancellation order. -/
theorem accounted {b : Buffer} (arena : Reachable a)
    (run : Serial a ⟨b, false⟩ Registration.empty ops xs v) :
    let keys := (xs.flatMap History.Event.returned ++ v.issued.toList).map Issued.provenance
    keys = writes ⟨b, false⟩ ops ∧ (keys ++ reserved ⟨b, false⟩ ops).Nodup ∧
    v.next_effect.toNat + 1 < 2^64 := by
  have history := serial_history run
  have link : Linked b ops xs := by
    unfold Linked
    rw [exact_writers run]
    exact List.Sublist.refl _
  refine ⟨?_, boundary link history, ?_⟩
  · rw [issue_conservation history]
    exact exact_writers run
  · have := ceiling arena link history
    omega

/-- After the stamp limit, polls can still drain earlier work. No new
    effect enters that stream, regardless of further issue attempts. -/
theorem after_limit {b : Buffer} (run : Serial a ⟨b, true⟩ t ops xs v) :
    xs.flatMap History.Event.returned ++ v.issued.toList = t.issued.toList ∧
    v.next_effect = t.next_effect := by
  have history := serial_history run
  have noIssues := exact_writers run
  rw [closed, List.map_eq_nil_iff] at noIssues
  constructor
  · rw [issue_conservation history, noIssues, List.append_nil]
  · apply UInt64.toNat_inj.mp
    simpa [noIssues] using (counters history).1

/-- With the same history observed by the ready loop, both increments
    have room. No independent provenance sublist assumption is needed. -/
theorem both_ids {b : Buffer} {handle reads} (arena : Reachable a)
    (run : Serial a ⟨b, false⟩ Registration.empty ops xs v)
    (driver : RoundGuard.Drive handle Registration.empty xs v reads) :
    v.next_effect.toNat + 1 < 2^64 ∧ v.next_round.toNat + 1 < 2^64 := by
  apply RoundGuard.room (b := b) (ops := ops) driver arena
  unfold Linked
  rw [exact_writers run]
  exact List.Sublist.refl _


private theorem extend (s : Sink) (ops more : List (Attempt a)) :
    ∃ w r, writes s (ops ++ more) = writes s ops ++ w ∧
      reserved s (ops ++ more) = reserved s ops ++ r := by
  induction ops generalizing s with
  | nil => exact ⟨_, _, rfl, rfl⟩
  | cons op ops ih =>
    obtain ⟨w, r, hw, hr⟩ := ih (s.grant (owner op) [0]).2
    refine ⟨w, r, ?_, ?_⟩
    · rw [List.cons_append, writes, writes, hw, List.append_assoc]
    · rw [List.cons_append, reserved, reserved]
      cases g : s.grant (owner op) [0] with
      | mk decision next =>
        rw [g] at hr
        cases decision <;> cases op <;> simp only [hr, List.cons_append]

/-- Start at an open sink and observe the first exhausted task in an
    arbitrary prefix. No later attempt adds even a reporting key. -/
theorem frozen_grants (b : Buffer) (ops more : List (Attempt a)) (task : TaskId)
    (failed : (Limit.run b (ops.map owner)).exhausted = some task) :
    writes ⟨b, false⟩ (ops ++ more) = writes ⟨b, false⟩ ops ∧
    reserved ⟨b, false⟩ (ops ++ more) = reserved ⟨b, false⟩ ops := by
  have orig := (partition ⟨b, false⟩ ops).length_eq
  have full := (partition ⟨b, false⟩ (ops ++ more)).length_eq
  obtain ⟨w, r, hw, hr⟩ := extend ⟨b, false⟩ ops more
  rw [Limit.implements_limit, List.length_append] at orig
  rw [Limit.implements_limit, List.map_append, Limit.failure_is_final _ _ _ _ failed,
      hw, hr, List.length_append, List.length_append, List.length_append] at full
  have emptyW : w = [] := List.length_eq_zero_iff.mp (by omega)
  have emptyR : r = [] := List.length_eq_zero_iff.mp (by omega)
  simp [hw, hr, emptyW, emptyR]

/-- At any later boundary, the unpolled prefix is precisely the effects
    returned since the failure followed by those still queued. The
    extension can never create an effect or consume another effect ID.
    Assumes completed serialized histories with this same prefix. -/
theorem drain_from_failure {b : Buffer} {u : Table A E} {more : List (Attempt a)}
    {later : Log E} {task : TaskId}
    (before : Serial a ⟨b, false⟩ t ops xs u)
    (whole : Serial a ⟨b, false⟩ t (ops ++ more) (xs ++ later) v)
    (failed : (Limit.run b (ops.map owner)).exhausted = some task) :
    later.flatMap History.Event.created = [] ∧
    later.flatMap History.Event.returned ++ v.issued.toList = u.issued.toList ∧
    v.next_effect = u.next_effect := by
  have none := exact_writers whole
  rw [(frozen_grants b ops more task failed).1, ← exact_writers before,
    List.flatMap_append, List.map_append] at none
  have empty : later.flatMap History.Event.created = [] := by simpa using none
  have early := serial_history before
  have late := serial_history whole
  refine ⟨empty, ?_, UInt64.toNat_inj.mp ?_⟩
  · have balance := issue_conservation late
    rw [List.flatMap_append, List.flatMap_append, empty, List.append_nil,
      ← issue_conservation early, List.append_assoc] at balance
    exact List.append_cancel_left balance
  · rw [(counters late).1, (counters early).1, List.flatMap_append, empty, List.append_nil]

end Runvil.EffectSources
