import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.RootWalk
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Shutdown
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.Settlement
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.inbox.Messages
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.inbox.Routing

/-!
Composing driver projections. The remaining obligations are at the edges
between the extracted modules. A queue trace needs successful calls on
each visited edge, with no bound on its number of turns.
-/
namespace Runvil.Registration
open Extracted Router Finished Router.Ready

variable {A P E S L F V W B T : Type}

private theorem unbind {X Y : Type} {mx : M X} {k : X → M Y} {y : Y}
    (eq : (mx >>= k) = Except.ok y) : ∃ x, mx = .ok x ∧ k x = .ok y := by
  cases mx with
  | error => contradiction
  | ok x => exact ⟨_, rfl, eq⟩

section ReadyQueue
variable {q : Queue A (Issued P E) S L F}

structure Workers (q : Queue A (Issued P E) S L F) : Prop where
  admit : ∀ a r b, q.admit a = .ok (r, b) → Internal a.effects b.effects
  step : ∀ a i r b, q.runChain a i = .ok (r, b) → Internal a.effects b.effects
  failed : ∀ a i err r b, q.failChain a i (.error err) = .ok (r, b) → Internal a.effects b.effects

variable (jobs : Workers q)
  (ended : ∀ s r t, finish q.life s r = .ok t → Internal s.effects t.effects)

private def lastState : Flow (Handoff.MachineState A P E S L F) → Handoff.MachineState A P E S L F
  | .stop s | .again s => s

include jobs ended in
private theorem tick_internal {s : Handoff.MachineState A P E S L F} {before after next}
    (call : tick q before after s = .ok next) :
    Internal s.effects (lastState next).effects := by
  unfold tick at call
  obtain ⟨_, read, path⟩ := unbind call
  cases read
  cases before
  · obtain ⟨_, pop, path⟩ := unbind path
    cases pop
    cases item : s.rest.ready.head? <;> rw [item] at path
    · obtain ⟨⟨r, a⟩, admit, outcome⟩ := unbind path
      have first := jobs.admit _ _ _ admit
      refine first.trans ?_
      cases r with
      | error =>
        obtain ⟨b, stop, close⟩ := unbind outcome
        cases close
        exact ended _ _ b stop
      | ok =>
        obtain ⟨_, _, rest⟩ := unbind outcome
        split at rest <;> cases rest <;> exact .same
    · obtain ⟨⟨r, a⟩, chain, outcome⟩ := unbind path
      have first := jobs.step _ _ _ _ chain
      refine first.trans ?_
      cases r with
      | ok decision =>
        cases decision with
        | none => cases outcome; exact .same
        | some =>
          obtain ⟨b, stop, close⟩ := unbind outcome
          cases close
          exact ended _ _ b stop
      | error =>
        obtain ⟨_, _, rest⟩ := unbind outcome
        split at rest
        · obtain ⟨_, _, rest⟩ := unbind rest
          obtain ⟨b, stop, close⟩ := unbind rest
          cases close
          exact ended _ _ b stop
        · obtain ⟨⟨decision, b⟩, recover, rest⟩ := unbind rest
          have second := jobs.failed _ _ _ _ _ recover
          refine second.trans ?_
          cases decision with
          | none => cases rest; exact .same
          | some =>
            obtain ⟨c, stop, close⟩ := unbind rest
            cases close
            exact ended _ _ c stop
  · obtain ⟨_, _, rest⟩ := unbind path
    obtain ⟨b, stop, close⟩ := unbind rest
    cases close
    exact ended _ _ b stop

include jobs ended in
theorem drained_internal {s t} (trace : Drained q s t) : Internal s.effects t.effects := by
  induction trace with
  | stop last => exact tick_internal jobs ended last
  | again next _ ih => exact (tick_internal jobs ended next).trans ih

end ReadyQueue

private theorem Internal.fold {X Y : Type} (table : X → History.State A P E)
    (f : X → Y → X) (items : List Y) (s : X)
    (localCall : ∀ a x, Internal (table a) (table (f a x))) :
    Internal (table s) (table (items.foldl f s)) := by
  induction items generalizing s with
  | nil => exact .same
  | cons x rest ih => exact (localCall _ x).trans (ih _)

section Settlement
open Runvil.Settlement

/-- Settlement can only affect the table by stopping individual backings.
    The owner's task-arena update precedes the first such callback. -/
theorem settled_internal (h : Settlement.Hooks B T) (table : T → History.State A P E)
    (stops : ∀ s p, Internal (table s.chains)
      (table (Settlement.cleanup h s .RunTerminated p).chains))
    {s t : Settlement.State B T} {n m}
    (call : settle_all_tasks h s .RunTerminated n = .ok (t, m)) :
    Internal (table s.chains) (table t.chains) := by
  rw [shutdown_no_push] at call
  cases call
  apply Internal.fold (fun a : Settlement.State B T => table a.chains)
  intro a owner
  unfold cleaned
  cases h.abandon a.tasks owner with
  | mk xs tasks =>
    apply Internal.fold (fun a : Settlement.State B T => table a.chains)
      (fun t p => Settlement.cleanup h t .RunTerminated p) xs { a with tasks }
    exact fun t p => stops t p

end Settlement

section Delivery
open Runvil.Suspended.Routing
variable {D : Type}

private theorem inline_preserves {err : String → D} {s t : Suspended.Routing.State A D}
    {id answer r} (call : inlineAnswer err s id answer = .ok (r, t)) :
    t.effects = s.effects := by
  unfold inlineAnswer at call
  obtain ⟨⟨_, _⟩, _, rest⟩ := unbind call
  obtain ⟨⟨_, _⟩, _, rest⟩ := unbind rest
  obtain ⟨result, _, rest⟩ := unbind rest
  cases result <;> cases rest <;> rfl

/-- Whether a message wakes a reader, queues, or interrupts an outstanding
    chat, its only potential effect-table change is a single orphan call.
    This includes failed inline responses. -/
theorem route_frame {h : Suspended.Routing.Hooks A D} {s t : Suspended.Routing.State A D}
    {task text r} (call : route h s task text = .ok (r, t)) :
    t.effects = s.effects ∨ ∃ i release, s.effects.orphan i = .ok (release, t.effects) := by
  unfold route at call
  obtain ⟨reader, _, rest⟩ := unbind call
  cases reader with
  | some =>
    obtain ⟨_, _, rest⟩ := unbind rest
    obtain ⟨_, _, rest⟩ := unbind rest
    obtain ⟨⟨b, _⟩, _, rest⟩ := unbind rest
    cases b
    all_goals
      obtain ⟨_, pair, rest⟩ := unbind rest
      cases pair
      obtain ⟨⟨_, _⟩, _, rest⟩ := unbind rest
      cases rest
      exact .inl rfl
  | none =>
    obtain ⟨round, _, rest⟩ := unbind rest
    cases round with
    | none =>
      obtain ⟨_, _, rest⟩ := unbind rest
      cases rest
      exact .inl rfl
    | some pair =>
      obtain ⟨_, i⟩ := pair
      obtain ⟨a, aborted, rest⟩ := unbind rest
      obtain ⟨⟨_, _⟩, _, rest⟩ := unbind rest
      obtain ⟨_, _, rest⟩ := unbind rest
      obtain ⟨_, _, rest⟩ := unbind rest
      obtain ⟨_, _, rest⟩ := unbind rest
      have eq := inline_preserves rest
      change t.effects = a.effects at eq
      rw [eq]
      unfold abort at aborted
      obtain ⟨⟨release, _⟩, orphan, rest⟩ := unbind aborted
      cases release with
      | none => cases rest; exact .inr ⟨_, _, orphan⟩
      | some p => cases p; contradiction


/-- In the routing projection the opaque item type also labels continuations.
    Instantiate it with issued records to expose the complete table. -/
theorem routed_internal {h : Suspended.Routing.Hooks (Issued P E) D}
    {s t : Suspended.Routing.State (Issued P E) D} {task text r}
    (call : route h s task text = .ok (r, t)) : Internal s.effects t.effects := by
  rcases route_frame call with same | ⟨_, _, dropped⟩
  · rw [same]
    exact .same
  · exact .next .same (.withdraw dropped) trivial

open Inbox.Messages

/-- A batch includes all attempts, even those after the first failure. -/
theorem deliveries_internal (h : Inbox.Messages.Hooks S D)
    (table : S → History.State A P E)
    (one : ∀ s text, Internal (table s.rest) (table (h.deliver s [0] text).2.rest))
    {s t : Inbox.Messages.State S} {r}
    (call : apply_deliveries h s = .ok (r, t)) : Internal (table s.rest) (table t.rest) := by
  have loop (xs : Inbox.Messages) (a : Inbox.Messages.State S) :
      Internal (table a.rest) (table (attempts h xs a).2.rest) := by
    induction xs generalizing a with
    | nil => exact .same
    | cons x xs ih =>
      have progress := one a x
      rw [attempts]
      cases hd : h.deliver a [0] x with
      | mk outcome mid =>
        rw [hd] at progress
        cases outcome <;> exact progress.trans (ih mid)
  rw [batch_exact] at call
  cases call
  exact loop _ { s with inboxes.delivered := [] }

/-- Connect apply_deliveries to each actual deliver_to call on main. -/
theorem main_route (h : Inbox.Messages.Hooks T D)
    (table : T → History.State (Issued P E) P E)
    (routeView : Inbox.Messages.State T → Suspended.Routing.State (Issued P E) D)
    (rules : Suspended.Routing.Hooks (Issued P E) D)
    (shared : ∀ s, (routeView s).effects = table s.rest)
    (linked : ∀ s text, let answer := h.deliver s [0] text
      route rules (routeView s) [0] text = .ok (answer.1, routeView answer.2)) :
    ∀ s text, Internal (table s.rest) (table (h.deliver s [0] text).2.rest) := by
  intro s text
  rw [← shared, ← shared]
  exact routed_internal (linked s text)

end Delivery

section Composition
variable {d : Handoff.Host A P E S L F V W}

def rootView (arena : S → RootWalk.Arena) (s : Handoff.MachineState A P E S L F) :
    RootWalk.State A P E L F :=
  ⟨s.effects, s.phase, s.rest.ready, arena s.rest.other⟩

/-- The concrete driver and each smaller extraction must agree on their
    shared fields. Keep the callback projections fixed across calls. -/
structure Views (d : Handoff.Host A P E S L F V W) (T B : Type) where
  arena : S → RootWalk.Arena
  checks : Handoff.MachineState A P E S L F → RootWalk.Checks L F
  start : ∀ s r t, d.startRoot s = .ok (r, t) →
    RootWalk.start (checks s) (rootView arena s) = .ok (r, rootView arena t)
  torn : Ready.Rest S → Teardown.Rest A
  teardown : ∀ s t, d.life.teardown s = .ok t →
    Teardown.teardown (project torn s) = .ok (project torn t)
  table : T → History.State A P E
  batch : Handoff.MachineState A P E S L F → Inbox.Messages.State T
  batchTable : ∀ s, table (batch s).rest = s.effects
  messages : Inbox.Messages.Hooks T (Diagnostic L F)
  delivery : ∀ s r t, d.deliver s = .ok (r, t) →
    Inbox.Messages.apply_deliveries messages (batch s) = .ok (r, batch t)
  owners : Handoff.MachineState A P E S L F → Settlement.State B T
  ownersTable : ∀ s, table (owners s).chains = s.effects
  tasks : Settlement.Hooks B T
  shutdown : ∀ s t, d.life.terminateTasks s = .ok t →
    Settlement.settle_all_tasks tasks (owners s) .RunTerminated 0 = .ok (owners t, 0)
  queue : Queue A (Issued P E) S L F
  life : queue.life = d.life
  finite : ∀ s t, d.drain s = .ok t → Drained queue s t

/-- It suffices to check one delivery, one task backing and the three
    worker operations. No history assumption on the whole step or its
    five immediate callbacks is then needed. -/
theorem callbacks (v : Views d T B) (jobs : Workers v.queue)
    (one : ∀ s text, Internal (v.table s.rest) (v.table (v.messages.deliver s [0] text).2.rest))
    (stop : ∀ s p, Internal (v.table s.chains)
      (v.table (Settlement.cleanup v.tasks s .RunTerminated p).chains)) : Callbacks d := by
  have shutdown : ∀ a b, d.life.terminateTasks a = .ok b → Internal a.effects b.effects := by
    intro a b call
    rw [← v.ownersTable a, ← v.ownersTable b]
    exact settled_internal v.tasks v.table stop (v.shutdown _ _ call)
  have torn : ∀ a b, d.life.teardown a = .ok b → Internal a.effects b.effects :=
    fun a b call => cleanup (v.teardown a b call)
  refine ⟨?_, ?_, ?_, shutdown, torn⟩
  · intro a r b call
    rw [← v.batchTable a, ← v.batchTable b]
    exact deliveries_internal v.messages v.table one (v.delivery _ _ _ call)
  · intro a r b call
    have proof := RootWalk.root_internal _ (v.start a r b call)
    exact proof
  · intro a b call
    refine drained_internal jobs ?_ (v.finite a b call)
    rw [v.life]
    intro s r t endCall
    unfold finish at endCall
    cases phase : s.phase <;> rw [phase] at endCall <;> try cases endCall; exact .same
    obtain ⟨x, hx, rest⟩ := unbind endCall
    obtain ⟨y, hy, last⟩ := unbind rest
    cases last
    exact (shutdown _ _ hx).trans (torn x y hy)

end Composition

end Runvil.Registration
