import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Ready
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.History

/-!
What can the host do with an empty Pending? Compose the extracted Step,
Ready and History operations at publication. A finite drain and coherent
ready-queue observer are required for live runs. Histories cover successful
effect-table calls from empty queues through the stall check, before the
current take_step. Their earlier polls are the earlier caller-visible polls.
This is a progress alternative, not termination of a chain or of its driver.
-/

namespace Runvil.Handoff
open Runvil.Extracted Runvil.Router Runvil.Router.Ready Runvil.Finished
open Runvil.History (Runs Event Unpaid)

variable {A P E S L F V W : Type}
abbrev Host (A P E S L F V W : Type) := Driver A (Issued P E) (Rest S) L F V W
abbrev MachineState (A P E S L F : Type) := Machine A (Issued P E) S L F

/-- A first poll, continuation poll or shutdown poll, never a repeat after Done.
The caller of this lemma supplies the actual finite drain when still live. -/
structure Cycle (d : Host A P E S L F V W) (s t : MachineState A P E S L F)
    (input : Bool) where
  drained : MachineState A P E S L F
  advanced : advance d s = .ok drained
  stopped : (∃ r, drained.phase = .Ending r) ∨
    (drained.phase = .Running ∧ d.readyEmpty drained.rest = drained.rest.ready.isEmpty ∧
      ∃ q start, Drained q start drained)
  checked : checkStall d drained = .ok (t, input)

/-- A history of actual effect-table calls at the pre-publication state. -/
structure Ledger (xs : List (Event P E)) (t : History.State A P E) where
  initial : History.State A P E
  empty : initial.outstanding = ∅
  clear : initial.issued = #[]
  clean : initial.withdrawn = #[]
  run : Runs initial xs t

variable {d : Host A P E S L F V W} {s t next : MachineState A P E S L F}
  {input : Bool} {xs : List (Event P E)}

private theorem publish_now (c : Cycle d s t input) :
    step d s = publish d t input := by
  simp only [step, c.advanced, bind, Except.bind, c.checked]

private theorem reason (c : Cycle d s t input) :
    (∃ r, t.phase = .Ending r) ∨
    (t.phase = .Running ∧ (input = true ∨
      ∃ (i : UInt64) (w : Waiting A), t.effects.outstanding[i]? = some (some w))) := by
  have check := c.checked
  rcases c.stopped with ⟨r, ending⟩ | ⟨active, observer, q, start, trace⟩
  · simp only [checkStall, ending, bind, Except.bind] at check
    rw [← (Prod.mk.inj (Except.ok.inj check)).1]
    exact .inl ⟨_, rfl⟩
  have empty : d.readyEmpty c.drained.rest = true := by
    rw [observer]
    rcases drain_quiet q trace with h | ⟨_, h⟩ | h
    · rw [h]; rfl
    · rw [active] at h; contradiction
    · rw [active] at h; contradiction
  by_cases wait : (d.mainReader c.drained.rest).isSome = true ∨
      ∃ (i : UInt64) (w : Waiting A), c.drained.effects.outstanding[i]? = some (some w)
  · rw [progress_possible d _ active (.inr wait)] at check
    obtain ⟨eq, flag⟩ := Prod.mk.inj (Except.ok.inj check)
    simp only [← eq, ← flag]
    exact .inr ⟨active, wait⟩
  have noneLeft : d.mainReader c.drained.rest = none := by
    cases reader : d.mainReader c.drained.rest
    · rfl
    · exact (wait (.inl (by rw [reader]; rfl))).elim
  have noLive : ∀ (i : UInt64) (p : Waiting A),
      c.drained.effects.outstanding[i]? ≠ some (some p) :=
    fun i w live => wait (.inr ⟨i, w, live⟩)
  rw [stalled d _ active empty noneLeft noLive] at check
  cases tasks : d.life.terminateTasks c.drained with
  | error => simp [finish, active, tasks, bind, Except.bind] at check
  | ok settled =>
    cases cleanup : d.life.teardown settled with
    | error => simp [finish, active, tasks, cleanup, bind, Except.bind] at check
    | ok torn =>
      simp only [finish, active, tasks, cleanup, bind, Except.bind] at check
      rw [← (Prod.mk.inj (Except.ok.inj check)).1]
      exact .inl ⟨_, rfl⟩

private theorem balance (log : Ledger xs t.effects) :
    xs.flatMap Event.returned ++ t.effects.issued.toList = xs.flatMap Event.created := by
  rw [History.issue_conservation log.run, log.clear, Array.toList_empty, List.nil_append]

private theorem current (log : Ledger xs t.effects) (i : UInt64)
    (mem : i ∈ t.effects.outstanding) :
    ∃ item ∈ xs.flatMap Event.created, item.id = i ∧ Unpaid xs item.id := by
  have h := (History.outstanding_exact log.run log.empty i).mp mem
  obtain ⟨before, item, after, eq, id, absent⟩ := h
  exact ⟨item, by rw [eq]; simp [Event.created], id,
    ⟨before, item, after, eq, rfl, by rw [id]; exact absent⟩⟩

private theorem live_not_withdrawn (log : Ledger xs t.effects) (i : UInt64) (w : Waiting A)
    (live : t.effects.outstanding[i]? = some (some w)) :
    i ∉ (report t.effects).toArray := by
  obtain ⟨_, _, _, poll, _, retired⟩ := History.withdrawal_report log.run log.empty log.clean
  rw [take_step_exact] at poll
  cases poll
  intro listed
  have lost := (retired i listed).2
  simp [EffectTable.arrive, removeEntry, live, bind, Except.bind] at lost

/-- Pending hands off exactly the undrained requests. If the host is not
waiting on input, some visible item still requires an answer. In a live run
one such item is *not* withdrawn and has an actual waiting continuation. -/
theorem pending_handoff (c : Cycle d s t input) (log : Ledger xs t.effects)
    {batch : Array (Issued P E)} {events : Array V} {withdrawn : Array UInt64} {flag : Bool}
    (poll : step d s = .ok (.Pending batch events withdrawn flag, next)) :
    let visible := xs.flatMap Event.returned ++ batch.toList
    visible = xs.flatMap Event.created ∧
    (flag = true ∨ ∃ item ∈ visible, Unpaid xs item.id ∧
      (next.phase = .Running → item.id ∉ withdrawn ∧
        ∃ w, next.effects.outstanding[item.id]? = some (some w))) := by
  rw [publish_now c] at poll
  have eq := balance (t := t) log
  rcases reason c with ⟨r, ending⟩ | ⟨running, waiting⟩
  · rw [publish_ending d _ r _ ending] at poll
    split at poll
    · simp [done] at poll
    · rename_i unpaid
      simp only [Std.HashMap.isEmpty_iff_forall_not_mem, Classical.not_forall,
        Classical.not_not] at unpaid
      obtain ⟨i, owed⟩ := unpaid
      obtain ⟨item, created, _, debt⟩ := current (t := t) log i owed
      unfold pending at poll
      cases poll
      exact ⟨eq, .inr ⟨item, eq.symm ▸ created, debt, by simp [ending]⟩⟩
  · rw [live_pending d t input (.inr running)] at poll
    unfold pending at poll
    cases poll
    refine ⟨eq, ?_⟩
    rcases waiting with yes | ⟨i, w, found⟩
    · exact .inl yes
    · have mem := Std.HashMap.mem_iff_isSome_getElem?.mpr
        (show t.effects.outstanding[i]?.isSome = true by rw [found]; rfl)
      obtain ⟨item, created, id, debt⟩ := current (t := t) log i mem
      refine .inr ⟨item, eq.symm ▸ created, debt, fun _ => ?_⟩
      rw [id]
      exact ⟨live_not_withdrawn (t := t) log _ _ found, w, found⟩

/-- With neither a fresh batch nor an inbox prompt, a previous poll
already gave the host an unpaid effect. While Running, immediately replying
routes that ID to its continuation, after erasing it from the table. -/
theorem empty_pending (c : Cycle d s t input) (log : Ledger xs t.effects)
    {events : Array V} {withdrawn : Array UInt64}
    (poll : step d s = .ok (.Pending #[] events withdrawn false, next)) :
    ∃ item ∈ xs.flatMap Event.returned, Unpaid xs item.id ∧
      (next.phase = .Running → item.id ∉ withdrawn ∧ ∃ w,
        ∀ {R : Type} (h : Hooks A (Issued P E) (Rest S) (Diagnostic L F) R) (r : R),
        resume h next item.id r = (do
          let (result, after) ← h.applyAnswer (paid next item.id) w r
          match result with
          | .ok _ => Except.ok after
          | .error e => h.finish after (.error e))) := by
  have owed := (pending_handoff c log poll).2
  simp only [List.append_nil, Bool.false_eq_true, false_or] at owed
  obtain ⟨item, posted, debt, live⟩ := owed
  refine ⟨item, posted, debt, fun running => ?_⟩
  obtain ⟨kept, w, found⟩ := live running
  refine ⟨kept, w, ?_⟩
  intro R h r
  rw [awaited h next item.id r (by simp [running]) w found]
  cases h.applyAnswer (paid next item.id) w r with
  | error => rfl
  | ok v => rcases v with ⟨_ | _, _⟩ <;> rfl

/-- Host protocol needed only to rule out paying a guessed, not-yet-published
ID. This weaker condition even allows duplicate answers and arbitrary order. -/
def PublishedAnswers (xs : List (Event P E)) : Prop :=
  ∀ i, Event.answer i ∈ xs → ∃ item ∈ xs.flatMap Event.returned, item.id = i

/-- Even if a step decides the result immediately, Done cannot discard a
request that the host never received. Issued records and previously published
records agree in full, including order, payload and provenance. -/
theorem done_no_loss (c : Cycle d s t input) (log : Ledger xs t.effects)
    (host : PublishedAnswers xs) {result : Outcome L F} {events : Array V} {unread : Array String}
    (poll : step d s = .ok (.Done result events unread, next)) :
    t.effects.issued = #[] ∧ xs.flatMap Event.returned = xs.flatMap Event.created := by
  rw [publish_now c] at poll
  have paid : t.effects.outstanding.isEmpty = true := by
    rcases reason c with ⟨r, ending⟩ | ⟨running, _⟩
    · rw [publish_ending d _ r _ ending] at poll
      split at poll
      · assumption
      · simp [pending] at poll
    · rw [live_pending d t input (.inr running)] at poll
      simp [pending] at poll
  have none := (History.completion_iff log.run log.empty).mp
    ((all_answered_iff _).mpr (Std.HashMap.isEmpty_iff_forall_not_mem.mp paid))
  have eq := balance (t := t) log
  have unique := History.ordered_ids log.run log.clear
  have separate := List.nodup_append.mp (show
      ((xs.flatMap Event.returned).map fun x => x.id.toNat) ++
      (t.effects.issued.toList.map fun x => x.id.toNat) |>.Nodup by
    rw [← List.map_append, unique]
    exact List.nodup_range')
  have drained : t.effects.issued.toList = [] := by
    apply List.eq_nil_iff_forall_not_mem.mpr
    intro item mem
    have created : item ∈ xs.flatMap Event.created :=
      eq ▸ List.mem_append.mpr (.inr mem)
    obtain ⟨event, inside, member⟩ := List.mem_flatMap.mp created
    cases event <;> simp [Event.created] at member
    subst item
    rename_i issued
    obtain ⟨before, after, split⟩ := List.append_of_mem inside
    have answer := none before _ after split
    obtain ⟨prev, posted, id⟩ := host issued.id (by rw [split]; simp [answer])
    exact separate.2.2 _ (List.mem_map_of_mem posted) _
      (List.mem_map_of_mem mem) (congrArg UInt64.toNat id)
  rw [drained, List.append_nil] at eq
  exact ⟨Array.toList_inj.mp drained, eq⟩

end Runvil.Handoff
