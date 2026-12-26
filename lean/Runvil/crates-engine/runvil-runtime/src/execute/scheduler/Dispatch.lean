import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Ending
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Arrive

/-! Handwritten projection of scheduler.rs through the first completion gate.
    Results are opaque, before the caller-code conversion in finished. We assume
    task settlement preserves the outstanding IDs and pending issue queue.
    Chains, events, answer payloads and the cancel flag are outside this model. -/
namespace Runvil.Dispatch

variable {α : Type}

inductive Phase (α : Type) where
  | fresh
  | running
  | ending (result : α)
  | done

structure State (α : Type) where
  phase : Phase α
  table : Table

/-- Scheduler::end. Only a running scheduler needs teardown. -/
def decide (s : State α) (result : α) : State α :=
  match s.phase with
  | .fresh => ⟨.ending result, s.table⟩
  | .running => ⟨.ending result, s.table.advance .orphanAll⟩
  | .ending _ | .done => s

/-- The actions and failure summarize apply_answer if the answer reaches it.
    For example, applying a successful render can issue another effect. -/
structure Reply (α : Type) where
  id : Nat
  actions : List Action := []
  failure : Option α := none

/-- The log records calls to apply_answer. A call need not wake a chain. -/
def resume (internal : α) (s : State α) (reply : Reply α) : State α × List Nat :=
  match s.phase with
  | .done => (s, [])
  | _ =>
    let paid := { s with table := s.table.advance (.arrive reply.id) }
    match s.table.arrival reply.id with
    | .orphaned => (paid, [])
    | .unknown => (decide paid internal, [])
    | .awaited =>
      let applied := { paid with table := paid.table.run reply.actions }
      match reply.failure with
      | none => (applied, [reply.id])
      | some error => (decide applied error, [reply.id])

theorem done_ignores_reply (internal : α) (t : Table) (r : Reply α) :
    resume internal ⟨.done, t⟩ r = (⟨.done, t⟩, []) := rfl

/-- The answer reaches apply_answer exactly when the run has not returned
    Done and a chain is still waiting for this ID. -/
theorem applies_iff (internal : α) (s : State α) (r : Reply α) :
    (resume internal s r).2 = [r.id] ↔ s.phase ≠ .done ∧ s.table.arrival r.id = .awaited := by
  cases hp : s.phase <;> cases ha : s.table.arrival r.id <;> simp [resume, hp, ha]
  all_goals cases hf : r.failure <;> rfl

theorem orphaned_discarded (internal : α) (t : Table) (r : Reply α)
    (orphaned : t.arrival r.id = .orphaned) :
    resume internal ⟨.running, t⟩ r = (⟨.running, t.advance (.arrive r.id)⟩, []) := by
  simp [resume, orphaned]

theorem unknown_ends_running (internal : α) (t : Table) (r : Reply α)
    (unknown : t.arrival r.id = .unknown) :
    resume internal ⟨.running, t⟩ r = (⟨.ending internal, t.advance .orphanAll⟩, []) := by
  have absent : r.id ∉ t.outstanding := by
    intro h
    by_cases a : r.id ∈ t.awaited <;> simp [Table.arrival, h, a] at unknown
  have keep : t.outstanding.filter (· != r.id) = t.outstanding := by
    apply List.filter_eq_self.mpr
    intro i hi
    exact bne_iff_ne.mpr (fun eq => absent (eq ▸ hi))
  simp [resume, unknown, decide, Table.advance, keep]

/-- Connect the extracted Rust arrival to the handwritten running-state router.
    Agreement after removal is at the boundary before apply_answer or teardown
    can make further changes to the table. -/
theorem extracted_routing {Map Pending IssuedEffect Error : Type}
    (lookup : Extracted.Lookup Map Pending) (remove : Extracted.Remove Map Pending Error)
    (contract : Extracted.Removes lookup remove) (rust : Extracted.EffectTable Map IssuedEffect)
    (t : Table) (agrees : Extracted.Agrees lookup rust.outstanding t)
    (internal : α) (r : Reply α) (i : UInt64) (id : i.toNat = r.id) :
    let routed := resume internal ⟨.running, t⟩ r
    ∃ answer m',
      rust.arrive remove i = .ok (answer, { rust with outstanding := m' }) ∧
      Extracted.Agrees lookup m' (t.advance (.arrive r.id)) ∧
      (routed.2 = [r.id] ↔ ∃ p, answer = .Awaited p) ∧
      (answer = .Orphaned → routed = (⟨.running, t.advance (.arrive r.id)⟩, [])) ∧
      (answer = .Unknown → routed = (⟨.ending internal, t.advance .orphanAll⟩, [])) := by
  obtain ⟨answer, m', call, _, kind, _, after⟩ :=
    Extracted.arrive_refines lookup remove contract rust t agrees i
  rw [id] at kind after
  refine ⟨answer, m', call, after, ?_, ?_, ?_⟩
  · rw [applies_iff]
    cases answer <;> simp [← kind, Extracted.Arrival.entry, Extracted.classify]
  · rintro rfl
    exact orphaned_discarded internal t r kind.symm
  · rintro rfl
    exact unknown_ends_running internal t r kind.symm

/-- If the run is still running, no intervening table actions can make a
    second answer to an allocated ID valid. -/
theorem duplicate_ends_running (internal : α) (t : Table) (r : Reply α)
    (allocated : r.id < t.nextId) (actions : List Action) :
    let now := (t.advance (.arrive r.id)).run actions
    resume internal ⟨.running, now⟩ r = (⟨.ending internal, now.advance .orphanAll⟩, []) :=
  unknown_ends_running _ _ _ (t.duplicate_unknown _ allocated actions)

theorem failed_application_tears_down (internal error : α) (t : Table) (i : Nat)
    (actions : List Action) (waiting : t.arrival i = .awaited) :
    let after := (t.advance (.arrive i)).run actions
    resume internal ⟨.running, t⟩ ⟨i, actions, some error⟩ =
      (⟨.ending error, after.advance .orphanAll⟩, [i]) := by
  simp [resume, waiting, decide]

/-- A queue drain is the take_step part of a poll. Completion is checked
    separately, so a trace can describe prefixes up to that check. -/
inductive Input (α : Type) where
  | answer (reply : Reply α)
  | finish (result : α)
  | takeStep

def run (internal : α) (s : State α) : List (Input α) → State α × List Nat
  | [] => (s, [])
  | .finish result :: rest => run internal (decide s result) rest
  | .takeStep :: rest => run internal { s with table := s.table.advance .step } rest
  | .answer r :: rest =>
    let (paid, log) := resume internal s r
    let (last, later) := run internal paid rest
    (last, log ++ later)

/-- After teardown all replies should just remove their own IDs. -/
def Input.action : Input α → Option Action
  | .answer r => some (.arrive r.id)
  | .finish _ => none
  | .takeStep => some .step

/-- Despite further end attempts and arbitrary replies, including duplicates
    and unknown IDs, the first result survives and no continuation is applied. -/
theorem first_result_wins (internal result : α) (t : Table) (inputs : List (Input α)) :
    run internal (decide ⟨.running, t⟩ result) inputs =
      (⟨.ending result, t.drain (inputs.filterMap Input.action)⟩, []) := by
  suffices closed : ∀ tab : Table, tab.awaited = [] →
      run internal ⟨.ending result, tab⟩ inputs =
        (⟨.ending result, tab.run (inputs.filterMap Input.action)⟩, []) from
    closed (t.advance .orphanAll) rfl
  induction inputs with
  | nil => exact fun _ _ => rfl
  | cons input rest ih =>
    intro tab empty
    cases input with
    | finish _ => exact ih tab empty
    | takeStep => exact ih (tab.advance .step) empty
    | answer r =>
      have paid : resume internal ⟨.ending result, tab⟩ r =
          (⟨.ending result, tab.advance (.arrive r.id)⟩, []) := by
        by_cases h : r.id ∈ tab.outstanding <;> simp [resume, Table.arrival, empty, h, decide]
      rw [run, paid]
      exact ih (tab.advance (.arrive r.id)) (by simp [Table.advance, empty])

/-- The completion gate immediately before finished converts caller errors. -/
def ready (s : State α) : Option α :=
  match s.phase with
  | .ending result => s.table.poll result
  | _ => none

/-- The first result is ready exactly when the replies include every ID
    outstanding at teardown. No hypothesis restricting apply_answer is needed. -/
theorem completion_iff (internal result : α) (t : Table) (inputs : List (Input α)) :
    ready (run internal (decide ⟨.running, t⟩ result) inputs).1 = some result ↔
      ∀ i ∈ t.outstanding, ∃ r : Reply α, .answer r ∈ inputs ∧ r.id = i := by
  rw [first_result_wins]
  have closed : .issue ∉ inputs.filterMap Input.action := by
    rintro h
    obtain ⟨event, _, h⟩ := List.mem_filterMap.mp h
    cases event <;> simp [Input.action] at h
  simp only [ready, Table.done_iff_all_answered _ _ _ closed, List.mem_filterMap]
  apply forall_congr'
  intro i
  apply forall_congr'
  intro _
  constructor
  · rintro ⟨event, mem, h⟩
    cases event with
    | answer r => exact ⟨r, mem, by simpa [Input.action] using h⟩
    | _ => simp [Input.action] at h
  · rintro ⟨r, mem, rfl⟩
    exact ⟨.answer r, mem, rfl⟩

end Runvil.Dispatch
