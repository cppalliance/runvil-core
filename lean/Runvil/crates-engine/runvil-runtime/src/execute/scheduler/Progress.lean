import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Handoff
import Runvil.«crates-engine».«runvil-runtime».src.execute.Run

/-!
Bounds for one invocation of Scheduler::drain, starting after deliveries
and root setup. Count the actual extracted loop turns, including the final
stop. Cancellation observations are arbitrary at each turn. A bound on
additional ready work is one sufficient condition, an observed cancel
is another. Neither condition bounds time spent inside a worker.
-/
namespace Runvil.Progress
open Extracted Router Router.Ready
variable {A I S L F : Type}

abbrev Reads := Nat → Bool × Bool

variable (q : Queue A I S L F) (reads : Reads)

def turn (n : Nat) (s : Machine A I S L F) :=
  tick q (reads n).1 (reads n).2 s

/-- Count positive queue growth above what was left after the head pop.
    Removing entries can offset pushes in that turn. Even a requeue of
    the same ID with unchanged queue length counts as fresh work. -/
def growth (s t : Machine A I S L F) : Nat :=
  t.rest.ready.length - s.rest.ready.tail.length

inductive Prefix (start : Machine A I S L F) : Nat → Machine A I S L F → Nat → Prop where
  | empty : Prefix start 0 start 0
  | more {n s t b} : Prefix start n s b → turn q reads n s = .ok (.again t) →
      Prefix start (n + 1) t (b + growth s t)

variable (start : Machine A I S L F)

/-- Only reached callbacks must return normally. The outer error is a
    model failure, distinct from a worker's ordinary Rust Err. -/
def Returning : Prop :=
  ∀ n s b, Prefix q reads start n s b → turn q reads n s ≠ .error ()

def Budget (limit : Nat) : Prop :=
  ∀ n s b, Prefix q reads start n s b → b ≤ limit

def StopsBy (limit : Nat) (final : Machine A I S L F) : Prop :=
  ∃ n s b, Prefix q reads start n s b ∧ n < limit ∧ turn q reads n s = .ok (.stop final)

variable {q reads start} {s t : Machine A I S L F} {n b limit : Nat}

/-- No spin on empty: if admission chooses to go around the loop again,
    it actually produced a ready entry. -/
theorem empty_progress (next : turn q reads n s = .ok (.again t))
    (empty : s.rest.ready = []) : t.rest.ready ≠ [] := by
  simp only [turn, tick, bind, Except.bind, empty, List.head?_nil, List.tail_nil] at next
  repeat' first | contradiction | split at next
  all_goals cases next
  all_goals intro bad; simp_all

private theorem charge (next : turn q reads n s = .ok (.again t)) :
    t.rest.ready.length + 1 ≤ s.rest.ready.length + 2 * growth s t := by
  unfold growth
  rw [List.length_tail]
  by_cases empty : s.rest.ready = []
  · have added := List.length_pos_iff.mpr (empty_progress next empty)
    omega
  · have initial := List.length_pos_iff.mpr empty
    omega

theorem Prefix.cost (run : Prefix q reads start n s b) :
    n + s.rest.ready.length ≤ start.rest.ready.length + 2 * b := by
  induction run with
  | empty => simp
  | more _ next ih => have step := charge next; omega

private theorem Prefix.close (run : Prefix q reads start n s b) (tail : Drained q s t) :
    Drained q start t := by
  induction run with
  | empty => exact tail
  | more _ next ih => exact ih (.again next tail)

theorem StopsBy.drained (run : StopsBy q reads start limit t) :
    Drained q start t ∧ Quiet t := by
  obtain ⟨_, _, _, prefixRun, _, stop⟩ := run
  have traced := prefixRun.close (.stop stop)
  exact ⟨traced, drain_quiet q traced⟩


/-- Inspect only a finite number of observations. This lemma assumes no
    bound on the number of continuing turns. -/
private theorem inspectTurns (returns : Returning q reads start) (k : Nat) :
    (∃ s b, Prefix q reads start k s b) ∨ ∃ final, StopsBy q reads start k final := by
  induction k with
  | zero => exact .inl ⟨_, _, .empty⟩
  | succ k ih =>
    rcases ih with ⟨a, work, prior⟩ | ⟨final, j, a, work, prior, bound, done⟩
    · cases step : turn q reads k a with
      | error failure => cases failure; exact (returns k a work prior step).elim
      | ok result =>
        cases result with
        | again => exact .inl ⟨_, _, .more prior step⟩
        | stop => exact .inr ⟨_, k, a, work, prior, Nat.lt_succ_self _, step⟩
    · exact .inr ⟨final, j, a, work, prior, by omega, done⟩

/-- With n initial ready entries and B extra entries, at most n + 2B
    turns continue. The next turn must stop. -/
theorem bounded (returns : Returning q reads start) (budget : Budget q reads start limit) :
    ∃ final, StopsBy q reads start (start.rest.ready.length + 2 * limit + 1) final := by
  apply (inspectTurns returns _).resolve_left
  rintro ⟨a, b, tooLong⟩
  have bound := budget _ _ _ tooLong
  have used := tooLong.cost
  omega

/-- The observation is indexed from zero. The drain can already have
    stopped earlier. No work budget or fairness assumption is needed. -/
theorem canceled (returns : Returning q reads start) (seen : (reads n).1 = true) :
    ∃ final, StopsBy q reads start (n + 1) final := by
  apply (inspectTurns returns _).resolve_left
  rintro ⟨a, b, continues⟩
  cases continues with
  | more _ next =>
    simp only [turn, seen, cancel_before_work, bind, Except.bind] at next
    split at next <;> cases next

/-- Executable interpretation of the drain callback. Exhaustion is a
    proof-model failure. No turn counter or timeout is added to Rust. -/
def observe (q : Queue A I S L F) (reads : Reads) :
    Nat → Nat → Machine A I S L F → M (Machine A I S L F)
  | 0, _, _ => .error ()
  | fuel + 1, k, a => do
    match ← turn q reads k a with
    | .again u => observe q reads fuel (k + 1) u
    | .stop u => pure u

private theorem Prefix.observe_from (run : Prefix q reads start n s b) :
    ∀ fuel, observe q reads (fuel + n) 0 start = observe q reads fuel n s := by
  induction run with
  | empty => exact fun _ => rfl
  | @more k a u cost _ next ih =>
    intro fuel
    rw [show fuel + (k + 1) = (fuel + 1) + k by omega, ih]
    simp only [observe, next, bind, Except.bind]

theorem StopsBy.result (run : StopsBy q reads start limit t) {fuel : Nat}
    (enough : limit ≤ fuel) : observe q reads fuel 0 start = .ok t := by
  obtain ⟨k, a, _, prior, bound, done⟩ := run
  rw [show fuel = (fuel - (k + 1) + 1) + k by omega, prior.observe_from]
  simp only [observe, done, bind, Except.bind, pure, Except.pure]


section Driver
variable {P E V W : Type}
variable (d : Handoff.Host A P E S L F V W) (queue : Queue A (Issued P E) S L F)

/-- Install the observed loop as the driver callback. Any larger
    sufficient bound gives the same returned state by StopsBy.result. -/
def driver (r : Reads) (fuel : Nat) : Handoff.Host A P E S L F V W :=
  { d with drain := observe queue r fuel 0 }

variable {queue} {before initial final checked : Handoff.MachineState A P E S L F}
    {r : Reads} {fuel : Nat} {input : Bool}

theorem resumed (active : before.phase = .Running)
    (delivered : d.deliver before = .ok (.ok (), initial))
    (still : initial.phase = .Running)
    (run : StopsBy queue r initial fuel final) :
    advance (driver d queue r fuel) before = .ok final := by
  have adjust (a : Handoff.MachineState A P E S L F) (live : a.phase = .Running) :
      { a with phase := .Running } = a := by rw [← live]
  simp only [driver, advance, active, adjust _ active, delivered, still, adjust _ still,
    bind, Except.bind, Bool.false_eq_true, ↓reduceIte, run.result (Nat.le_refl _)]

/-- On a continuation step where delivery succeeds, the bounded or
    cancelled trace supplies the finite drain needed by Handoff. The
    observer and post-drain stall check remain explicit. -/
def cycle (active : before.phase = .Running)
    (delivered : d.deliver before = .ok (.ok (), initial))
    (still : initial.phase = .Running)
    (run : StopsBy queue r initial fuel final)
    (phase : final.phase = .Running ∨ ∃ result, final.phase = .Ending result)
    (observer : d.readyEmpty final.rest = final.rest.ready.isEmpty)
    (done : checkStall d final = .ok (checked, input)) :
    Handoff.Cycle (driver d queue r fuel) before checked input where
  drained := final
  advanced := resumed d active delivered still run
  stopped := phase.elim
    (fun live => .inr ⟨live, observer, queue, initial, run.drained.1⟩) Or.inl
  checked := done


private theorem stall_returns
    (finishReturns : ∀ err, ∃ result, finish d.life final (.error err) = .ok result) :
    ∃ pair, checkStall d final = .ok pair := by
  have query : ∃ b, final.effects.has_awaited = .ok b := ⟨_, rfl⟩
  obtain ⟨b, found⟩ := query
  cases phase : final.phase <;>
    simp only [checkStall, bind, Except.bind, phase, found, Bool.false_eq_true, ↓reduceIte]
  all_goals try exact ⟨_, rfl⟩
  have same : { final with phase := .Running } = final := by rw [← phase]
  rw [same]
  repeat' first | exact ⟨_, rfl⟩ | split
  all_goals
    rename_i bad
    have normal (e : Finished.Diagnostic L F) (u : Unit) :
        finish d.life final (.error e) ≠ .error u := by
      obtain ⟨_, ok⟩ := finishReturns e
      rw [ok]
      simp
    exact (normal _ _ bad).elim

private theorem publish_returns (a : Handoff.MachineState A P E S L F) (waiting : Bool) :
    ∃ pair, publish d a waiting = .ok pair := by
  cases phase : a.phase <;> cases paid : a.effects.outstanding.isEmpty <;>
    simp only [publish, take_step_exact, EffectTable.all_answered, Lib.isEmpty,
      bind, Except.bind, paid, phase, Bool.false_eq_true, ↓reduceIte] <;>
    exact ⟨_, rfl⟩

/-- The observed public continuation step reaches a result. The last
    remaining return assumption is for a possible post-drain stall
    failure. Neither Pending nor Done is assumed in advance. -/
theorem poll_returns (active : before.phase = .Running)
    (delivered : d.deliver before = .ok (.ok (), initial))
    (still : initial.phase = .Running)
    (run : StopsBy queue r initial fuel final)
    (finishReturns : ∀ err, ∃ result, finish d.life final (.error err) = .ok result) :
    ∃ out next, Public.step (driver d queue r fuel) ⟨before⟩ = .ok (out, next) := by
  obtain ⟨⟨a, waiting⟩, check⟩ := stall_returns (driver d queue r fuel) finishReturns
  obtain ⟨⟨out, next⟩, issued⟩ := publish_returns (driver d queue r fuel) a waiting
  refine ⟨out, ⟨next⟩, ?_⟩
  simp only [Public.step, step, resumed d active delivered still run, bind, Except.bind,
    check, issued, pure, Except.pure]

end Driver

end Runvil.Progress
