import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.Backing
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.admission.Release
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Teardown

/-! A projection of the recursive backing walk on retained chain slots.
    Task abandonment may recursively close other trees. It cannot restore
    a released slot. Call links are stable through the entire traversal.
    Joins affect external scopes and do not write the chain arena. -/
namespace Runvil.Registration.Backing.ReleaseTree
open Extracted Tasks Admission Admission.Release

abbrev Slots (X : Type) := UInt32 → Teardown.Chain X
variable {X A P E B : Type}

def close (s : Slots X) (i : UInt32) : Slots X :=
  fun j => if j = i then (s j).closed else s j

/-- The state just before routing the result, after owned-task settlement.
    Even an error in that settlement passes through the same cleanup. -/
def finishSlot (s : Slots X) (settled : Admission.State) (id : UInt32) :=
  (close s id, finish settled id)

theorem finished (s : Slots X) (settled : Admission.State) (id : UInt32) :
    let out := finishSlot s settled id
    id ∉ out.2.holding ∧ out.1 id = (s id).closed ∧
      ClearEnded.Released (out.1 id).payload ∧
      ∀ j, j ≠ id → out.1 j = s j := by
  simp [finishSlot, (exact_release _ _).2.2, close, Teardown.Chain.closed,
    (ClearEnded.cleared _).1]
  grind

variable (a : Admission.Arena) (ids : List UInt32) (h : Hooks B)

def tracked : Hooks (B × Slots X) where
  call_children _ := children a ids
  abandon_owned_tasks s i :=
    let (owned, tasks) := h.abandon_owned_tasks s.1 i
    (owned, tasks, s.2)
  clear_ended s i := (h.clear_ended s.1 i, close s.2 i)

private def Covers (s t : Slots X) (target : UInt32 → Prop) : Prop :=
  ∀ i, t i = (s i).closed ∨ t i = s i ∧ ¬target i

private theorem Covers.thenDo {s t u : Slots X} {r q p : UInt32 → Prop}
    (st : Covers s t r) (tu : Covers t u q) (split : ∀ i, p i → r i ∨ q i) :
    Covers s u p := by
  intro i
  have twice : (s i).closed.closed = (s i).closed := by
    simp [Teardown.Chain.closed, ClearEnded.idempotent]
  specialize st i
  specialize tu i
  specialize split i
  grind

private theorem unbind {U V : Type} {m : M U} {f : U → M V} {y : V}
    (eq : (m >>= f) = Except.ok y) : ∃ x, m = .ok x ∧ f x = .ok y := by
  cases m with
  | error => contradiction
  | ok x => exact ⟨_, rfl, eq⟩

private abbrev Store (A P E B X : Type) := Backing.State A P E (B × Slots X)
variable {s t : Store A P E B X}

private theorem each {Y : Type} (f : Store A P E B X → Y → M (Store A P E B X))
    (target : Y → UInt32 → Prop)
    (step : ∀ u x v, f u x = .ok v → Covers u.tasks.2 v.tasks.2 (target x))
    (xs : List Y) (call : xs.foldlM f s = .ok t) :
    Covers s.tasks.2 t.tasks.2 (fun i => ∃ x ∈ xs, target x i) := by
  induction xs generalizing s with
  | nil => cases call; exact fun _ => .inr ⟨rfl, by simp⟩
  | cons x xs ih =>
    rw [List.foldlM_cons] at call
    obtain ⟨u, first, rest⟩ := unbind call
    apply (step s x u first).thenDo (ih rest)
    simp

variable (order : Earlier a)

private def direct : TaskBacking → UInt32 → Prop
  | .Chain r _, i => i ∈ visits a order ids r
  | .Effect _, _ => False

private theorem effect {k : UInt64} (call : abort_effect s k = .ok t) :
    t.tasks.2 = s.tasks.2 := by
  unfold abort_effect at call
  obtain ⟨⟨_, _⟩, _, eq⟩ := unbind call
  cases eq
  rfl

private theorem coverage {n : Nat} {b : TaskBacking}
    (call : end_backing (tracked a ids h) n s b = .ok t) :
    Covers s.tasks.2 t.tasks.2 (direct a ids order b) := by
  induction n generalizing s t b with
  | zero => contradiction
  | succ n ih =>
    cases b with
    | Effect k =>
      rw [effect (k := k) call]
      exact fun _ => .inr ⟨rfl, id⟩
    | Chain r _ =>
      rw [end_backing, abort_subtree] at call
      obtain ⟨u, calls, rest⟩ := unbind call
      cases owned : h.abandon_owned_tasks u.tasks.1 r with
      | mk items tasks =>
        simp only [tracked, owned] at rest
        obtain ⟨v, nested, rest⟩ := unbind rest
        obtain ⟨ks, _, rest⟩ := unbind rest
        obtain ⟨w, waits, done⟩ := unbind rest
        cases done
        have child := each _ (fun i => direct a ids order (.Chain i 0))
          (fun _ _ _ => ih) _ calls
        have more : Covers u.tasks.2 v.tasks.2 _ :=
          each (s := {u with tasks := (tasks, u.tasks.2)}) _ (direct a ids order)
            (fun _ _ _ => ih) items nested
        have leaf := each _ (fun _ _ => False)
          (fun _ _ _ eq i => .inr ⟨congrFun (effect eq) i, id⟩) ks.toList waits
        have after : Covers u.tasks.2 w.tasks.2 (fun _ => False) :=
          more.thenDo leaf (fun _ no => no.elim)
        have last : Covers w.tasks.2 (close w.tasks.2 r) (fun i => i = r) := by
          intro i
          by_cases eq : i = r
          · exact .inl (by simp [close, eq])
          · exact .inr ⟨by simp [close, eq], eq⟩
        apply child.thenDo (after.thenDo last (p := fun i => i = r) (fun _ eq => .inr eq))
        intro i mem
        change i ∈ visits a order ids r at mem
        rw [visits, List.mem_append] at mem
        rcases mem with sub | here
        · obtain ⟨c, _, hc⟩ := List.mem_flatMap.mp sub
          exact .inl ⟨c.val, c.property, hc⟩
        · exact .inr (List.mem_singleton.mp here)

include order in
/-- A caller cancelling a chain-backed task releases its full inline call
    tree, including frames, access handles and retained context. Additional
    trees may close through owned-task callbacks. No slot can be repurposed
    or reopened by those callbacks. The same walk preserves reply debts. -/
theorem cancelled {n : Nat} {r : UInt32} {tag : UInt64}
    (complete : ∀ i p, a.kind i = .Call p → i ∈ ids)
    (call : end_backing (tracked a ids h) n s (.Chain r tag) = .ok t) :
    Preserves s.table t.table ∧
    (∀ i, t.tasks.2 i = s.tasks.2 i ∨ t.tasks.2 i = (s.tasks.2 i).closed) ∧
    ∀ i, Within a i r →
      let before := s.tasks.2 i
      let after := t.tasks.2 i
      after.entered = none ∧ after.access = none ∧ ClearEnded.Released after.payload ∧
        after.task = before.task ∧ after.payload.1.ctx.emitter = before.payload.1.ctx.emitter ∧
        after.closed = after := by
  have safe := coverage a ids h order call
  refine ⟨(ended call).1, fun i => ?_, fun i within => ?_⟩
  · exact (safe i).elim Or.inr (fun hit => .inl hit.1)
  · have gone := (safe i).resolve_right fun live =>
      live.2 (borrowers_visited a order ids complete within)
    rw [gone]
    exact ⟨rfl, rfl, (ClearEnded.cleared _).1, rfl, (ClearEnded.cleared _).2.1,
      by simp [Teardown.Chain.closed, ClearEnded.idempotent]⟩

/-- A timer or other effect-backed cancellation must not close any chain. -/
theorem effect_only {n : Nat} {k : UInt64}
    (call : end_backing (tracked a ids h) n s (.Effect k) = .ok t) :
    t.tasks.2 = s.tasks.2 := by
  cases n with
  | zero => contradiction
  | succ => exact effect (k := k) call

end Runvil.Registration.Backing.ReleaseTree
