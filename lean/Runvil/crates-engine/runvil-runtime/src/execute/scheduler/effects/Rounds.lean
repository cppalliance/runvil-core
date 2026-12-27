import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Capacity
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.chat.ModelDispatch

/-! A render answer can try to issue a Chat after ordinary stamping has
    stopped. Recover the allowance for this attempt from the live table
    itself. Unanswered or withdrawn effects need no fairness assumption. -/
namespace Runvil.Rounds
open History Extracted Capacity
open Emitter (Provenance)

variable {A E : Type}
abbrev Table (A E : Type) := History.State A Provenance E

/-- Only the call shapes are prescribed. In particular, a resumed refusal
    must have received the actual Render continuation from arrive. We do
    not require uniqueness of replies or ownership of a Render credit.
    The index is one until the last unpaired direct attempt, then zero. -/
inductive Steps (s : Table A E) : List (Event Provenance E) → Table A E → Nat → Prop where
  | start : Steps s [] s 1
  | ordinary {xs u t k e} : Steps s xs u k → Call u e t → e.rounds = 0 →
      Steps s (xs ++ [e]) t k
  | issued {xs u v t k c p e r i} : Steps s xs u k → Call u .round v →
      v.issue c p e r = .ok (i, t) → (∀ x, r ≠ .Render x) →
      Steps s (xs ++ [.round, .issue ⟨i, p, e⟩]) t k
  | direct {xs u t} : Steps s xs u 1 → Call u .round t → Steps s (xs ++ [.round]) t 0
  | resumed {xs u v t k i c key} : Steps s xs u k →
      u.arrive Router.removeEntry i = .ok (.Awaited ⟨c, .Render key⟩, v) →
      Call v .round t → Steps s (xs ++ [.answer i, .round]) t k

private def Covers (t : Table A E) (ids : List UInt64) : Prop :=
  ∀ i c b, t.outstanding[i]? = some (some (Waiting.mk c (.Render b))) → i ∈ ids

variable {s u v t : Table A E} {xs : List (Event Provenance E)}
  {k : Nat} {ids : List UInt64}

private theorem stays (h : Covers u ids) {e : Event Provenance E}
    (step : Call u e t) (quiet : e.created = []) : Covers t ids := by
  intro i c b live
  rcases live_source step live with prior | fresh
  · exact h i c b prior
  · simp [quiet] at fresh

private theorem consume (h : Covers u ids) {i c key}
    (got : u.arrive Router.removeEntry i = .ok (.Awaited ⟨c, .Render key⟩, v)) :
    (ids.erase i).length + 1 = ids.length ∧ Covers v (ids.erase i) := by
  obtain ⟨live, table⟩ := receipt got
  have mem := h i c key live
  constructor
  · have len := List.length_erase_of_mem mem
    have pos := List.length_pos_of_mem mem
    omega
  · intro j d x found
    rw [table, Std.HashMap.getElem?_erase] at found
    split at found
    · cases found
    · rename_i ne
      have different : j ≠ i := by intro eq; subst j; simp at ne
      exact (List.mem_erase_of_ne different).mpr (h j d x found)

private theorem allow (h : Covers u ids) (fund : Dispatch xs ids.length k)
    {e : Event Provenance E} (step : Call u e t) (noRound : e.rounds = 0) :
    ∃ more, Covers t more ∧ Dispatch (xs ++ [e]) more.length k := by
  by_cases quiet : e.created = []
  · exact ⟨ids, stays h step quiet, .passive fund quiet noRound⟩
  cases e <;> try contradiction
  case issue item =>
    refine ⟨item.id :: ids, ?_, .render fund⟩
    intro i c b live
    rcases live_source step live with held | newId
    · exact List.mem_cons_of_mem _ (h i c b held)
    · simp [Event.created] at newId
      simp [newId]
  all_goals simp [Event.created] at quiet

theorem account (steps : Steps s xs t k) (empty : s.outstanding = ∅) :
    Runs s xs t ∧ ∃ n, Dispatch xs n k := by
  suffices Runs s xs t ∧ ∃ ids, Covers t ids ∧ Dispatch xs ids.length k by
    obtain ⟨history, ids, _, d⟩ := this
    exact ⟨history, ids.length, d⟩
  induction steps with
  | start =>
    refine ⟨.start, [], ?_, .start⟩
    intro i c b live
    simp [empty] at live
  | ordinary _ step zero ih =>
    obtain ⟨history, ids, h, fund⟩ := ih
    exact ⟨.next history step, allow h fund step zero⟩
  | issued _ number issue other ih =>
    obtain ⟨history, ids, h, fund⟩ := ih
    rw [show [_, _] = [Event.round] ++ [_] from rfl, ← List.append_assoc]
    refine ⟨.next (.next history number) (.issue issue), ids, ?_, ?_⟩
    · exact fun i c b held => stays h number rfl i c b (render_not_created issue other held)
    · rw [List.append_assoc]; exact .model fund
  | direct _ number ih =>
    obtain ⟨history, ids, h, fund⟩ := ih
    exact ⟨.next history number, ids, stays h number rfl, .direct fund⟩
  | @resumed xs u v t k i c key _ got number ih =>
    obtain ⟨history, ids, h, fund⟩ := ih
    obtain ⟨length, covers⟩ := consume h got
    have paid : Dispatch (xs ++ [.answer i]) ids.length k := .passive fund rfl rfl
    rw [← length] at paid
    rw [show [Event.answer i, Event.round] = [Event.answer i] ++ [Event.round] from rfl,
      ← List.append_assoc]
    exact ⟨.next (.next history (.answer got)) number, _, stays covers number rfl, .resumed paid⟩

theorem capacity {V : Type} {a : ChainCapacity.Arena}
    {b : Emitter.EventBuffer V} {ts : List Emitter.TaskId}
    (steps : Steps s xs t k) (empty : s.outstanding = ∅)
    (initial : s.next_effect = 0) (zero : s.next_round = 0) (funded : Backed a b ts xs) :
    t.next_effect.toNat + 1 < 2^64 ∧ t.next_round.toNat + 1 < 2^64 := by
  obtain ⟨history, n, dispatch⟩ := account steps empty
  have := effect_bound history initial funded
  have := round_bound history initial zero funded dispatch
  omega

section Model
open ModelDispatch
variable {D Op S Err V : Type}
  {a : ChainCapacity.Arena} {b : Emitter.EventBuffer V} {ts : List Emitter.TaskId}
  {initial : Table (Payload D) (Effect D Op)}
  {events : List (Event Provenance (Effect D Op))}
  (r : ModelDispatch.State D Provenance Op S Err)
  (chain : UInt32) (debug : Option D) (commit : UInt64 → Option Previous) (origin : Origin)

/-- The funding invariant is needed up to the current request, never an
    assumed successful next increment. -/
structure Prefix (initial t : Table A E) (events : List (Event Provenance E))
    (remaining : Nat) (a : ChainCapacity.Arena) (b : Emitter.EventBuffer V)
    (ts : List Emitter.TaskId) : Prop where
  steps : Steps initial events t remaining
  empty : initial.outstanding = ∅
  effect : initial.next_effect = 0
  round : initial.next_round = 0
  funded : Backed a b ts events

theorem accepted (prior : Prefix initial r.effects events k a b ts)
    (p : Provenance) (grant : (r.rest.chains chain).ctx = some p) :
    let id := r.effects.next_round
    let e : Effect D Op := request commit origin id
    let out := queued (numbered r) chain p e (continuation debug origin id)
    model r chain debug commit origin = .ok (.issued r.effects.next_effect, out) ∧
    Steps initial (events ++ [.round, .issue ⟨r.effects.next_effect, p, e⟩]) out.effects k := by
  obtain ⟨ei, ri⟩ := capacity prior.steps prior.empty prior.effect prior.round prior.funded
  refine ⟨(ModelDispatch.issued r chain debug commit origin p grant ri ei).1, ?_⟩
  refine .issued prior.steps (.round (round_exact r.effects origin ri).1)
    (issue_exact (numbered r).effects chain p _ (continuation debug origin _) ei).1 ?_
  intro x
  cases origin <;> simp [continuation]

theorem refused_direct (prior : Prefix initial r.effects events 1 a b ts)
    (denied : (r.rest.chains chain).ctx = none) :
    model r chain debug commit origin = .ok (.stampLimit, numbered r) ∧
      Steps initial (events ++ [.round]) (numbered r).effects 0 := by
  have ri := (capacity prior.steps prior.empty prior.effect prior.round prior.funded).2
  exact ⟨(refused r chain debug commit origin denied ri).1,
    .direct prior.steps (.round (round_exact r.effects origin ri).1)⟩

/-- Even with no direct attempt left, a genuine Render answer can spend
    a round. The table has room, and no new effect becomes outstanding. -/
theorem refused_render {before : Table (Payload D) (Effect D Op)}
    (prior : Prefix initial before events k a b ts)
    (id : UInt64) (key : Payload D)
    (got : before.arrive Router.removeEntry id = .ok (.Awaited ⟨chain, .Render key⟩, r.effects))
    (denied : (r.rest.chains chain).ctx = none) :
    model r chain debug commit .Chat = .ok (.stampLimit, numbered r) ∧
      Steps initial (events ++ [.answer id, .round]) (numbered r).effects k := by
  have ri := (capacity prior.steps prior.empty prior.effect prior.round prior.funded).2
  have unchanged := (counters (Runs.next .start (.answer got))).2
  change r.effects.next_round.toNat = before.next_round.toNat + 0 at unchanged
  have room : r.effects.next_round.toNat + 1 < 2^64 := by omega
  exact ⟨(refused r chain debug commit .Chat denied room).1,
    .resumed prior.steps got (.round (round_exact r.effects Origin.Chat room).1)⟩

end Model

end Runvil.Rounds
