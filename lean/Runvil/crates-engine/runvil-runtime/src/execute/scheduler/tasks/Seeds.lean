import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.chain.FrameEntry

/-! Track task data by arena slot. An item denotes the identity of a
    shared JSON payload. The dispatch adapter checks the single Arc::new
    for a present item. The registration adapter follows the move into
    the fresh worker. No payload copy is charged for a Rust move. Lua
    conversion and the caller's creation of the request are separate. -/
namespace Runvil.SeedSlots
open Registration Registration.Spawn TimerRegistration Reservations.FreshPaths

def lookup (slots : Seeds) (i : UInt32) (m : SectionJson.Metadata)
    (text : ReplayKey.Bytes) (task : TaskPaths.TaskId) :=
  let fields : SysRead.Object SectionJson.Value :=
    fun k => (SectionJson.read {m with index := (slots i).index} text task k).map some
  SysRead.read (.live fields) (.field "index")

/-- Only this slot's seed determines the index. Entry ID, other
    metadata and task identity may change independently. -/
def Observes (slots : Seeds) (i : UInt32) (seed : ClearEnded.TaskSeed) : Prop :=
  (slots i).item = seed.item ∧
  ∀ m text task, lookup slots i m text task =
    match seed.index with
    | none => .error
    | some index => .convert (.number index.toNat)

private theorem observes_of (slots : Seeds) (i : UInt32) (s : ClearEnded.TaskSeed)
    (same : slots i = s) : Observes slots i s := by
  refine ⟨congrArg ClearEnded.TaskSeed.item same, ?_⟩
  intro m text task
  have index := SectionJson.luaIndex {m with index := (slots i).index} text task
  cases h : s.index with
  | none => exact index.1.mpr (by simp [same, h])
  | some x => exact index.2.2 x (by simp [same, h])

variable {w : World} {cs es : Ledger} {g : Admission.Arena} {owner : UInt32}
    (slots : Seeds) (seed : ClearEnded.TaskSeed)

/-- A successful spawn hands the supplied item and index to the exact
    worker enqueued. Every existing slot, including the spawner, retains
    its seed. The same assertion covers a worker with no index. -/
theorem worker (m : Metadata) (link : Linked w cs es g)
    (live : owner.toNat < w.arena.chains.length)
    (room : (w.scheduler.chains owner).next_child.toNat < 2^32 - 1)
    (space : w.arena.chains.length < w.arena.max_chains) :
    let task := key (w.scheduler.chains owner)
    ∃ i out log, dispatch w owner m [] = some ((.ok (task, i), out), log) ∧
      out.queue.spawned = w.queue.spawned ++ [(i, m.record)] ∧
      let assigned := assign slots seed (.ok (task, i))
      Observes assigned i seed ∧
      ∀ j : UInt32, j.toNat < w.arena.chains.length → assigned j = slots j := by
  obtain ⟨i, out, log, run, index, _, queue, _⟩ := success m link live room space 1
  refine ⟨i, out, log, run, queue, observes_of _ _ _ (by simp [assign]), ?_⟩
  intro j old
  have ne : j ≠ i := by intro h; subst j; omega
  simp [assign, startSeeds, ne]

/-- Neither refusal transfers a seed. The chain's child counter
    advances only when the lineage reservation itself succeeded. -/
theorem refused (m : Metadata) (link : Linked w cs es g)
    (live : owner.toNat < w.arena.chains.length)
    (noSpace : w.arena.chains.length = w.arena.max_chains) :
    let c := w.scheduler.chains owner
    ∃ reason out log, dispatch w owner m [] = some ((.error reason, out), log) ∧
      assign slots seed (.error reason) = slots ∧ out.queue = w.queue ∧
      (out.scheduler.chains owner).next_child.toNat =
        if c.next_child.toNat = 2^32 - 1 then c.next_child.toNat else c.next_child.toNat + 1 := by
  by_cases full : (w.scheduler.chains owner).next_child.toNat = 2^32 - 1
  · exact ⟨_, _, _, Spawn.full w owner m full, rfl, rfl, by simp [full]⟩
  · have bound := (w.scheduler.chains owner).next_child.toNat_lt
    obtain ⟨log, run, _, inc, _, queue, _⟩ := capacity m link live (by omega) noSpace
    exact ⟨_, _, log, run, rfl, queue, by simpa [full] using inc⟩

def afterChild (slots : Seeds) (change : Children.Changes) : Seeds :=
  match change.installed with
  | none => slots
  | some i => startSeeds slots i

/-- A call or execute shares task identity, yet neither inherits the
    task's seed. Failure leaves the original slots intact. -/
theorem child {E : Type} (p : Children.Setup E) (mode : Children.Mode) (ready : List UInt32)
    (link : Linked w cs es g) (live : owner.toNat < w.arena.chains.length)
    (counter : p.nextChild = (w.scheduler.chains owner).next_child.toNat)
    (count : p.count = w.arena.chains.length) (cap : p.capacity = w.arena.max_chains) :
    let (err, change) := Children.dispatch p mode ready
    let updated := afterChild slots change
    (∀ j : UInt32, j.toNat < w.arena.chains.length → updated j = slots j) ∧
    match change.installed with
    | none => err.isSome ∧ updated = slots
    | some i => err = none ∧ Observes updated i ⟨none, none⟩ ∧
        ((ChildLinks.called g owner i).chains i).task = (g.chains owner).task := by
  have spec := ChildLinks.dispatch p mode ready link live counter count cap
  generalize Children.dispatch p mode ready = result at spec ⊢
  obtain ⟨err, change⟩ := result
  cases h : change.installed with
  | none =>
    simp only [h, afterChild] at spec ⊢
    exact ⟨fun _ _ => trivial, spec.1, trivial⟩
  | some i =>
    simp only [h, afterChild] at spec ⊢
    obtain ⟨ok, _, _, index, _, task, _⟩ := spec
    refine ⟨?_, ok, observes_of _ _ _ ?_, task⟩
    · intro j old
      have ne : j ≠ i := by intro eq; subst j; omega
      simp [startSeeds, ne]
    · simp only [startSeeds, ↓reduceIte]
      rfl

end Runvil.SeedSlots
