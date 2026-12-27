import Runvil.«crates-engine».«runvil-runtime».src.execute.Registration

/-! A host can answer withdrawn requests, receive new work in the
    course of resuming, and poll again with no fresh batch. Count polls
    across the entire run. This is conditional on individual polls and
    effect table calls returning normally, including counter space. -/
namespace Runvil.HostProgress
open Runvil.Extracted Router History

variable {A P E S L F V W : Type}

abbrev Table (A P E : Type) := History.State A P E

/-- One unit for each existing debt or still-available effect ID. -/
def left (s : Table A P E) := s.outstanding.size + (2^64 - 1 - s.next_effect.toNat)

private theorem erased {s t : Table A P E} {i a}
    (arrival : s.arrive removeEntry i = .ok (a, t)) :
    t = {s with outstanding := s.outstanding.erase i} := by
  unfold EffectTable.arrive removeEntry at arrival
  cases h : s.outstanding[i]? with
  | none => rw [h] at arrival; cases arrival; rfl
  | some x => rw [h] at arrival; cases x <;> cases arrival <;> rfl

/-- An actual outstanding reply spends exactly one unit, even for
    orphans. A duplicate or guessed ID can never count as progress. -/
theorem answered {s t : Table A P E} {id : UInt64} (call : Call s (.answer id) t) :
    left t + (if id ∈ s.outstanding then 1 else 0) = left s := by
  cases call with
  | answer arrival =>
    rw [erased arrival]
    simp only [left, Std.HashMap.size_erase]
    split
    · rename_i mem
      have nonempty : s.outstanding.size ≠ 0 := by
        intro zero
        have h : s.outstanding.isEmpty = true := by simp [Std.HashMap.isEmpty_eq_size_eq_zero, zero]
        exact Std.HashMap.isEmpty_iff_forall_not_mem.mp h _ mem
      omega
    · omega

/-- Issuance transfers a unit from ID space to the map. Withdrawals,
    teardown, round allocation and collection do not add units. -/
theorem monotone {s t : Table A P E} {ev} (call : Call s ev t) : left t ≤ left s := by
  cases call with
  | @issue _ c p e r i h =>
    by_cases fits : s.next_effect.toNat + 1 < 2^64
    · obtain ⟨issued, inc⟩ := issue_exact s c p e r fits
      rw [issued] at h
      cases h
      simp only [left, inc, Std.HashMap.size_insert]
      split <;> omega
    · unfold EffectTable.issue Lib.increment at h
      rw [ite_eq_right fits] at h
      contradiction
  | answer h => have eq := answered (.answer h); omega
  | @withdraw _ id _ h =>
    cases found : s.outstanding[id]? with
    | none => rw [orphan_missing s id found] at h; cases h; exact Nat.le_refl _
    | some value =>
      have mem := Std.HashMap.mem_iff_isSome_getElem?.mpr (show s.outstanding[id]?.isSome = true by
        rw [found]; rfl)
      cases value
      case' none => rw [(orphan_repeated s id found).1] at h
      case' some w => rw [orphan_open s id w found] at h
      all_goals cases h; simp [left, Std.HashMap.size_insert, mem]
  | teardown h =>
    rw [orphan_all_spec] at h
    cases h
    unfold left
    apply Nat.add_le_add_right
    unfold orphaned
    exact Nat.le_trans Std.HashMap.size_ofList_le (by simp only [List.length_map, Std.HashMap.length_toList, Nat.le_refl])
  | poll h => rw [take_step_exact] at h; cases h; exact Nat.le_refl _
  | @round _ _ o _ h =>
    by_cases fits : s.next_round.toNat + 1 < 2^64
    · rw [(round_exact s o fits).1] at h
      cases h
      exact Nat.le_refl _
    · unfold EffectTable.number_round Lib.increment at h
      rw [ite_eq_right fits] at h
      contradiction

theorem calls {s t : Table A P E} {xs} (run : Runs s xs t) : left t ≤ left s := by
  induction run with
  | start => exact Nat.le_refl _
  | next _ call ih => exact Nat.le_trans (monotone call) ih

/-- A completed step, including a pre-publication handoff. Instances
    can start in different phases and use different driver inputs. -/
structure Poll (A P E S L F V W : Type) where
  driver : Handoff.Host A P E S L F V W
  before : Handoff.MachineState A P E S L F
  checked : Handoff.MachineState A P E S L F
  after : Handoff.MachineState A P E S L F
  input : Bool
  cycle : Handoff.Cycle driver before checked input
  internal : Registration.Internal before.effects checked.effects
  out : Step (Issued P E) L F V
  actual : Public.step driver ⟨before⟩ = .ok (out, ⟨after⟩)
  waits : Nat

variable {a b : Poll A P E S L F V W}
  {batch : Array (Issued P E)} {events : Array V} {wd : Array UInt64} {flag : Bool}

private theorem polled (a : Poll A P E S L F V W) :
    step a.driver a.before = .ok (a.out, a.after) := by
  have actual := a.actual
  cases h : step a.driver a.before with
  | error => simp [Public.step, h, bind, Except.bind] at actual
  | ok pair =>
    obtain ⟨out, next⟩ := pair
    simp [Public.step, h, bind, Except.bind, pure, Except.pure] at actual ⊢
    exact actual

private theorem pending (h : a.out = .Pending batch events wd flag) :
    a.checked.effects.take_step = .ok ((batch, wd), a.after.effects) := by
  have result := polled a
  rw [h] at result
  simp only [step, a.cycle.advanced, bind, Except.bind, a.cycle.checked] at result
  generalize a.after = after at result ⊢
  cases phase : a.checked.phase <;> cases paid : a.checked.effects.outstanding.isEmpty <;>
    simp only [publish, take_step_exact, EffectTable.all_answered, Lib.isEmpty, bind, Except.bind,
      paid, phase, Bool.false_eq_true, ↓reduceIte] at result <;>
    cases result <;> exact take_step_exact _

/-- When no input is requested, a registered host can actually choose
    an unpaid request, even from an earlier batch or during teardown. -/
theorem available (h : a.out = .Pending batch events wd false)
    {seen : List (Issued P E)} (known : Registration.Registered seen a.before.effects) :
    ∃ item ∈ seen ++ batch.toList, item.id ∈ a.after.effects.outstanding := by
  obtain ⟨xs, run, _, seenEq⟩ := known.internal a.internal
  have log : Handoff.Ledger xs a.checked.effects :=
    ⟨Registration.empty, rfl, rfl, rfl, run⟩
  have result := polled a
  rw [h] at result
  have options := (Handoff.pending_handoff a.cycle log result).2
  obtain ⟨item, visible, debt, _⟩ := options.resolve_left (by decide)
  have take := pending h
  rw [take_step_exact] at take
  have same := (Prod.mk.inj (Except.ok.inj take)).2
  rw [← same, ← seenEq]
  exact ⟨item, visible, (outstanding_exact run rfl _).mpr debt⟩

private theorem internal {s t : Table A P E} (work : Registration.Internal s t) :
    left t ≤ left s := by
  induction work with
  | same => exact Nat.le_refl _
  | next _ call _ ih => exact Nat.le_trans (monotone call) ih

private theorem published (h : a.out = .Pending batch events wd flag) :
    left a.after.effects ≤ left a.before.effects :=
  Nat.le_trans (monotone (.poll (pending h))) (internal a.internal)

/-- Between Pending polls, answer at least one real debt or spend an
    input allowance on a waiting poll. Other successful calls can occur
    before and after the reply, including more replies or new issues. -/
inductive Follow : Poll A P E S L F V W → Poll A P E S L F V W → Prop where
  | reply {first next : Poll A P E S L F V W} {batch events wd flag xs ys s t i} :
      first.out = .Pending batch events wd flag →
      Runs first.after.effects xs s → i ∈ s.outstanding →
      Call s (.answer i) t → Runs t ys next.before.effects →
      next.waits = first.waits → Follow first next
  | input {first next : Poll A P E S L F V W} {batch events wd xs} :
      first.out = .Pending batch events wd true →
      Runs first.after.effects xs next.before.effects →
      first.waits = next.waits + 1 → Follow first next

def budget (a : Poll A P E S L F V W) := left a.before.effects + a.waits

theorem decreases (follow : Follow a b) : budget b < budget a := by
  unfold budget
  cases follow with
  | reply result first owed answer last waits =>
    have poll := published result
    have head := calls first
    have paid := answered answer
    rw [ite_eq_left owed] at paid
    have tail := calls last
    omega
  | input result work waits =>
    have poll := published result
    have next := calls work
    omega

inductive Path (first : Poll A P E S L F V W) : Nat → Poll A P E S L F V W → Prop where
  | start : Path first 0 first
  | next {n current next} : Path first n current → Follow current next → Path first (n + 1) next

/-- Every responsive trajectory obeys the same bound. Here n counts
    intervening Pending results, excluding the current poll. -/
theorem bound {n} (path : Path a n b) : n + budget b ≤ budget a := by
  induction path with
  | start => simp
  | next _ link ih => have := decreases link; omega

def done (a : Poll A P E S L F V W) : Prop :=
  ∃ outcome events unread, a.out = .Done outcome events unread

/-- Starting at any completed poll, if every reachable Pending receives
    a responsive continuation, the host reaches Done within the budget
    plus one poll. This includes failure and cancellation as terminal
    results. Input-only waits need a separate finite allowance. -/
theorem eventual (first : Poll A P E S L F V W)
    (responsive : ∀ n current, Path first n current → ¬ done current →
      ∃ next, Follow current next) :
    ∃ n last, Path first n last ∧ done last ∧ n + 1 ≤ budget first + 1 := by
  apply Classical.byContradiction
  intro never
  have extend (k : Nat) : ∃ last, Path first k last := by
    induction k with
    | zero => exact ⟨_, .start⟩
    | succ k ih =>
      obtain ⟨current, path⟩ := ih
      have cost := bound path
      have more : ¬ done current := fun terminal =>
        never ⟨k, current, path, terminal, by omega⟩
      obtain ⟨_, link⟩ := responsive k current path more
      exact ⟨_, .next path link⟩
  obtain ⟨last, path⟩ := extend (budget first + 1)
  have bad := bound path
  omega

/-- For a fresh run the bound simplifies to the 64-bit effect space
    plus permitted waits, including the final poll. -/
theorem fresh {n} (path : Path a n b) (start : a.before.effects = Registration.empty) :
    n + 1 ≤ 2^64 + a.waits := by
  have cost := bound path
  unfold budget left at cost
  rw [start] at cost
  change n + _ ≤ 0 + (2^64 - 1 - 0) + a.waits at cost
  omega

/-- For a completed run, the number of Pending polls cannot exceed
    the actual published request count plus input-only continuations.
    Polls returning an empty batch are included in this count. -/
theorem published_bound {n} (path : Path a n b) (start : a.before.effects = Registration.empty)
    (terminal : done b) {seen : List (Issued P E)}
    (known : Registration.Registered seen b.before.effects) :
    n ≤ seen.length + (a.waits - b.waits) := by
  obtain ⟨outcome, events, unread, result⟩ := terminal
  have actual := b.actual
  rw [result] at actual
  have ids := (Registration.done_complete known b.cycle b.internal actual).2
  have count := congrArg List.length ids
  simp only [List.length_map, List.length_range'] at count
  have cost := bound path
  have last := internal b.internal
  unfold budget at cost
  unfold left at cost last
  rw [start] at cost
  change n + _ ≤ 0 + (2^64 - 1 - 0) + a.waits at cost
  omega

end Runvil.HostProgress
