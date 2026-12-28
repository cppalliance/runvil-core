import Runvil.«crates-engine».«runvil-lua».src.protocol.parse.SpawnIndex
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Requests
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.Seeds

/-! Trace a parsed spawn through a possible delay, then a successful
    preflight and registration. Assume the resumed request is the saved
    one and the shared item represents the converted input. The dispatch
    adapter checks the construction of TaskSeed at the handler boundary.
    The observation ends at the argument to Lua number conversion. -/
namespace Runvil.SeedSlots
open Registration Registration.Spawn TimerRegistration Reservations.FreshPaths
open SpawnIndex

def submit (r : String × Raw) (item : Option Nat) (s : Admission.State)
    (owners : Admission.Owners) (id : UInt32) :
    Option (Admission.RustM (Requests.Handoff ClearEnded.TaskSeed)) :=
  match parse r with
  | .Request index => some (Requests.dispatch ⟨.Spawn, ⟨item, index⟩⟩ s owners id)
  | _ => none

def optionField : Option Nat → Raw
  | none => .nil
  | some n => .integer n

private theorem parsed (n : Option Nat) (fits : ∀ x ∈ n, x < 2^63) :
    parse (direct (optionField n)) = .Request (n.map UInt64.ofNat) := by
  cases n with
  | none => exact (missing .nil).1.mpr rfl
  | some x =>
    have h := fits x rfl
    apply (SpawnIndex.accepted (.integer x) (UInt64.ofNat x) (by intro i eq; cases eq; omega)).mpr
    rw [UInt64.toNat_ofNat', Nat.mod_eq_of_lt (by omega)]

/-- The same index reaches an admitted worker even if the initial
    attempt had to queue. A fanout arm at offset i supplies exactly the
    same request as an explicit index i + 1. -/
theorem delivered {w : World} {cs es : Ledger} {g : Admission.Arena}
    {id : UInt32} (owners : Admission.Owners) (slots : Seeds)
    (item : Option Nat) (n : Option Nat) (fits : ∀ x ∈ n, x < 2^63)
    (m : Metadata) (link : Linked w cs es g)
    (live : id.toNat < w.arena.chains.length)
    (room : (w.scheduler.chains id).next_child.toNat < 2^32 - 1)
    (space : w.arena.chains.length < w.arena.max_chains)
    (free : owners id = none ∨ ∃ h, owners id = some h ∧ h ∈ w.queue.holding) :
    let wire := direct (optionField n)
    let seed : ClearEnded.TaskSeed := ⟨item, n.map UInt64.ofNat⟩
    let request : Requests.Request _ := ⟨.Spawn, seed⟩
    (∀ i, n = some (i + 1) → arm i = wire) ∧
    (∀ (prior : Admission.State) h, owners id = some h → h ∉ prior.holding →
      submit wire item prior owners id =
        some (.ok (.saved request {prior with resuming := prior.resuming ++ [(id, h)]}))) ∧
    submit wire item w.queue owners id =
      some (.ok (.called .dispatch_spawn request w.queue none)) ∧
    ∃ task i out log, dispatch w id m [] = some ((.ok (task, i), out), log) ∧
      out.queue.spawned = w.queue.spawned ++ [(i, m.record)] ∧
      let after := assign slots seed (.ok (task, i))
      (after i).item = item ∧
      ∀ fields text path, lookup after i fields text path =
        match n with
        | none => .error
        | some x => .convert (.number x) := by
  intro wire seed request
  refine ⟨?_, ?_, ?_, ?_⟩
  · intro i eq
    unfold wire
    rw [eq]
    rfl
  · intro prior h owned absent
    simp only [wire, submit, parsed n fits]
    exact congrArg some (Requests.deferred request prior owners id rfl h owned absent)
  · simp only [wire, submit, parsed n fits]
    exact congrArg some (Requests.forward request w.queue owners id (Or.inr free))
  · obtain ⟨i, out, log, run, queue, obs, _⟩ := worker slots seed m link live room space
    refine ⟨_, i, out, log, run, queue, obs.1, ?_⟩
    intro fields text path
    rw [obs.2]
    cases n with
    | none => rfl
    | some x =>
      have h := fits x rfl
      simp [seed, UInt64.toNat_ofNat', Nat.mod_eq_of_lt (show x < 2^64 by omega)]

end Runvil.SeedSlots
