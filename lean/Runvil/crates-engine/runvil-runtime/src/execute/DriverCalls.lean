import Runvil.«crates-engine».«runvil-runtime».src.execute.Registration
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Teardown

/-! Derive the pre-publication history from the driver's state-changing
callbacks. The body of each driver method is the existing Rust extraction.
These are obligations on successful calls only. -/
namespace Runvil.Registration
open Extracted Router Finished
variable {A P E S L F V W : Type}

theorem Internal.trans {a b c : History.State A P E}
    (ab : Internal a b) (bc : Internal b c) : Internal a c := by
  induction bc with
  | same => exact ab
  | next _ call privateCall ih => exact .next ih call privateCall

theorem cleanup {s t : Teardown.State A (Issued P E) S}
    (call : Teardown.teardown s = .ok t) : Internal s.effects t.effects := by
  obtain ⟨_, eq, _, cleared, _⟩ := Teardown.teardown_spec s
  rw [eq] at call
  cases call
  exact .next .same (.teardown cleared) trivial

private theorem unbind {X Y : Type} {mx : M X} {k : X → M Y} {y : Y}
    (eq : (mx >>= k) = Except.ok y) : ∃ x, mx = .ok x ∧ k x = .ok y := by
  cases mx with
  | error => contradiction
  | ok x => exact ⟨_, rfl, eq⟩

private theorem ok_bind {X Y : Type} (x : X) (k : X → M Y) :
    (Except.ok x >>= k) = k x := rfl

abbrev RunState (A P E S L F : Type) := State A (Issued P E) S L F

structure Callbacks (d : Driver A (Issued P E) S L F V W) : Prop where
  deliver : ∀ a r b, d.deliver a = .ok (r, b) → Internal a.effects b.effects
  root : ∀ a r b, d.startRoot a = .ok (r, b) → Internal a.effects b.effects
  drain : ∀ a b, d.drain a = .ok b → Internal a.effects b.effects
  settle : ∀ a b, d.life.terminateTasks a = .ok b → Internal a.effects b.effects
  teardown : ∀ a b, d.life.teardown a = .ok b → Internal a.effects b.effects

variable {s t : RunState A P E S L F} {d : Driver A (Issued P E) S L F V W} (links : Callbacks d)
include links

theorem finish_internal {r : Outcome L F} (call : finish d.life s r = .ok t) :
    Internal s.effects t.effects := by
  unfold finish at call
  cases phase : s.phase <;> rw [phase] at call <;> try cases call; exact .same
  obtain ⟨a, ha, rest⟩ := unbind call
  obtain ⟨b, hb, last⟩ := unbind rest
  cases last
  exact (links.settle _ _ ha).trans (links.teardown a b hb)

theorem advancement (call : advance d s = .ok t) : Internal s.effects t.effects := by
  unfold advance at call
  -- Name the continuations emitted by Lean's do notation. Proving each
  -- suffix once avoids repeating the drain argument on each startup path.
  extract_lets done drain failure root deliver at call
  have drained : ∀ b, drain b = .ok t → Internal b.effects t.effects := by
    intro b run
    unfold drain at run
    cases phase : b.phase <;> rw [phase] at run <;> try cases run; exact .same
    simp only [ok_bind, ↓reduceIte] at run
    obtain ⟨z, next, last⟩ := unbind run
    cases last
    exact links.drain { b with phase := .Running } _ next
  have started : ∀ a, root a = .ok t → Internal a.effects t.effects := by
    intro a run
    unfold root at run
    cases phase : a.phase <;> rw [phase] at run <;>
        simp only [ok_bind, Bool.false_eq_true, ↓reduceIte] at run
    case Running => exact drained { a with phase := .Running } run
    case Ending r => exact drained { a with phase := .Ending r } run
    case Done => exact drained { a with phase := .Done } run
    obtain ⟨success, _, rest⟩ := unbind run
    cases success with
    | error err =>
      simp only at rest
      split at rest
      · exact drained { a with phase := .Ending (.error d.canceled) } rest
      · exact drained { a with phase := .Ending (.error err) } rest
    | ok =>
      simp only at rest
      split at rest
      · obtain ⟨z, next, last⟩ := unbind rest
        have ended := finish_internal links next
        exact ended.trans (drained z last)
      · obtain ⟨⟨result, mid⟩, ha, after⟩ := unbind rest
        have first := links.root _ _ mid ha
        refine first.trans ?_
        cases result with
        | ok => exact drained mid after
        | error =>
          obtain ⟨z, next, last⟩ := unbind after
          exact (finish_internal links next).trans (drained z last)
  have delivered : ∀ pair, deliver pair = .ok t → Internal s.effects t.effects := by
    rintro ⟨p, stop⟩ run
    cases stop with
    | true => exact started { s with phase := p, rest := d.keep s.rest } run
    | false =>
      unfold deliver at run
      simp only [Bool.false_eq_true, ↓reduceIte] at run
      obtain ⟨⟨result, mid⟩, ha, after⟩ := unbind run
      have first := links.deliver _ _ mid ha
      refine first.trans ?_
      cases result with
      | ok => exact started mid after
      | error =>
        obtain ⟨z, next, last⟩ := unbind after
        exact (finish_internal links next).trans (started z last)
  cases phase : s.phase <;> rw [phase] at call <;> simp only [ok_bind] at call
  · exact delivered (.Fresh, false) call
  · exact delivered (.Running, false) call
  · rename_i r; exact delivered (.Ending r, true) call
  · exact delivered (.Done, false) call

theorem stall_check {input : Bool} (call : checkStall d s = .ok (t, input)) :
    Internal s.effects t.effects := by
  have query : ∃ b, s.effects.has_awaited = .ok b := ⟨_, rfl⟩
  obtain ⟨_, q⟩ := query
  cases phase : s.phase <;>
    simp only [checkStall, ok_bind, phase, q, Bool.false_eq_true, ↓reduceIte] at call <;>
    try cases call; exact .same
  repeat' first | (cases call; exact .same) | split at call
  all_goals
    obtain ⟨z, next, last⟩ := unbind call
    cases last
    exact finish_internal (s := { s with phase := .Running }) links next

omit links in
theorem cycle_internal {h : Handoff.Host A P E S L F V W}
    {before after : Handoff.MachineState A P E S L F} {input : Bool}
    (rules : Callbacks h) (c : Handoff.Cycle h before after input) :
    Internal before.effects after.effects :=
  (advancement rules c.advanced).trans (stall_check rules c.checked)

end Runvil.Registration
