import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Children
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.admission.Release

/-! One current chain per task. Use the final arena for a finite run
    prefix, with stable parent links and earlier parents. The set tracks
    the deepest unfinished chain of each task, including blocked leaves.
    It is a proof device, not an extra collection in the scheduler.

    A trace supplies actual starts, successful synchronous handoffs,
    returns and removals. The worker and the deferred request must both
    be current at each earlier turn. This does not establish that all
    wake sources respect that requirement. -/
namespace Runvil.Admission.Focus
open Suspended

abbrev Current := UInt32 → Prop

def handoff (live : Current) (fromId toId : UInt32) : Current :=
  fun j => j = toId ∨ (j ≠ fromId ∧ live j)

inductive History (a : Arena) : Current → Prop where
  | empty : History a (fun _ => False)
  | start {live i} : History a live → (a.kind i).parent = none →
      (∀ j, live j → j.toNat < i.toNat) → History a (fun j => j = i ∨ live j)
  | enter {live i child} : History a live → live i → a.kind child = .Call i →
      History a (handoff live i child)
  | resume {live i parent} : History a live → live i → Release.recipient a i = some parent →
      History a (handoff live i parent)
  | endChains {live} (keep : UInt32 → Prop) : History a live →
      History a (fun j => live j ∧ keep j)

variable {a : Arena} {live : Current} {i j h : UInt32}

private theorem below (order : Earlier a) (edge : (a.kind i).parent = some j) :
    j.toNat < i.toNat := by
  apply order i j
  change (a.chains i).kind.parent = some j at edge
  change (match (a.chains i).kind with
    | .Root => none | .Call k => some k | .Task => a.tasks (a.chains i).task) = _
  cases k : (a.chains i).kind <;> rw [k] at edge <;> cases edge; rfl

/-- Slot lookup stops at the task, even if the task is itself nested. -/
theorem owner (order : Earlier a) (found : slot a order i = some h) :
    a.kind h = .Task ∧ h.toNat ≤ i.toNat := by
  induction i using slot.induct a order with
  | case1 i stop task =>
    rw [slot, stop, task] at found
    cases found
    exact ⟨task, Nat.le_refl _⟩
  | case2 i stop other =>
    rw [slot, stop] at found
    cases k : a.kind i <;> rw [k] at found
    · contradiction
    · contradiction
    · exact (other k).elim
  | case3 i p edge ih =>
    rw [slot, edge] at found
    exact ⟨(ih found).1, Nat.le_trans (ih found).2 (Nat.le_of_lt (below order edge))⟩

private theorem transfer (order : Earlier a) {old next : UInt32}
    (present : live old) (same : slot a order old = slot a order next)
    (unique : ∀ x y k, live x → live y → slot a order x = some k → slot a order y = some k → x = y) :
    ∀ x y k, handoff live old next x → handoff live old next y →
      slot a order x = some k → slot a order y = some k → x = y := by
  rintro x y k (rfl | ⟨dx, hx⟩) (rfl | ⟨dy, hy⟩) sx sy
  · rfl
  · exact (dy (unique _ _ _ hy present sy (same.trans sx))).elim
  · exact (dx (unique _ _ _ hx present sx (same.trans sy))).elim
  · exact unique _ _ _ hx hy sx sy

/-- Sequential siblings can share an arena and a task, but two
    different current chains can never claim the same task slot. -/
theorem exclusive (order : Earlier a) (trace : History a live) :
    ∀ x y k, live x → live y → slot a order x = some k → slot a order y = some k → x = y := by
  induction trace with
  | empty => exact fun _ _ _ hx => hx.elim
  | @start prev n _ base fresh ih =>
    have self : ∀ k, slot a order n = some k → k = n := by
      intro k eq
      rw [slot, base] at eq
      cases knd : a.kind n <;> rw [knd] at eq <;> cases eq
      rfl
    have before : ∀ x k, prev x → slot a order x = some k → k ≠ n := by
      rintro x k mem found rfl
      exact Nat.not_le_of_lt (fresh x mem) (owner order found).2
    rintro x y k (rfl | hx) (rfl | hy) sx sy
    · rfl
    · exact (before _ _ hy sy (self k sx)).elim
    · exact (before _ _ hx sx (self k sy)).elim
    · exact ih _ _ _ hx hy sx sy
  | @enter _ old child _ present edge ih =>
    apply transfer order present _ ih
    rw [slot.eq_1 a order child, edge]
    rfl
  | @resume _ child parent _ present sent ih =>
    apply transfer order present _ ih
    rw [slot.eq_1 a order child]
    unfold Release.recipient at sent
    cases k : a.kind child <;> rw [k] at sent <;> cases sent
    rfl
  | endChains _ _ ih => exact fun x y k hx hy => ih x y k hx.1 hy.1

/-- A successful call or execute puts a single, newly installed child
    at the back. The caller ceases to be current until the child returns. -/
theorem enter {E : Type} (p : Children.Setup E) (m : Children.Mode)
    (ready : List UInt32) (c : Children.Changes)
    (trace : History a live) (active : live i) (prior : i.toNat < p.count)
    (success : Children.dispatch p m ready = (none, c))
    (linked : ∀ child, c.installed = some child → a.kind child = .Call i) :
    ∃ child, c.installed = some child ∧ c.ready = ready ++ [child] ∧
      History a (handoff live i child) ∧ handoff live i child child ∧
      ¬handoff live i child i := by
  obtain ⟨_, child, fresh, rfl⟩ := Children.child_ready p m ready c success
  have ne : i ≠ child := by intro hit; subst child; omega
  exact ⟨child, rfl, rfl, .enter trace active (linked _ rfl), .inl rfl, by simp [handoff, ne]⟩

/-- After settlement and the determinism stop check, a returning call
    answers only its waiting parent. Both a value and an ordinary failure
    transfer the turn. An occupied answer slot is handled separately. -/
theorem back {A E : Type} (order : Earlier a) (trace : History a live)
    (active : live i) (link : a.kind i = .Call j) (internal : String → E)
    (s : Routing.State A E) (r : Running A E)
    (waiting : (s.chains.states j).suspended = some r) (free : r.answer = none)
    (outcome : Except E A) :
    let response := outcome.map Answer.Call
    Release.recipient a i = some j ∧
    History a (handoff live i j) ∧ handoff live i j j ∧ ¬handoff live i j i ∧
    ∃ c, c.suspended = some {r with answer := some response} ∧
      c.parked = (s.chains.states j).parked ∧
      Routing.inlineAnswer internal s j response =
        .ok (.ok (), {s with chains := s.chains.put j c, ready := s.ready ++ [j]}) := by
  intro response
  have sent : Release.recipient a i = some j := by rw [Release.recipient, link]; rfl
  have earlier := below order (i := i) (j := j) (by rw [link]; rfl)
  have ne : i ≠ j := by intro eq; subst j; omega
  obtain ⟨c, ok, saved, parked, _⟩ := accepts_once internal _ r waiting free response response
  exact ⟨sent, .resume trace active sent, .inl rfl, by simp [handoff, ne],
    c, saved, parked, Children.inline_spec internal s j response _ c ok⟩

/-- Earlier heads can be observed at different times. All that is
    needed is a current-chain history at each observation. -/
theorem separate (order : Earlier a) (held : slot a order i = some h)
    (heads : List UInt32) (other : i ∉ heads)
    (observed : ∀ k ∈ heads, ∃ f, History a f ∧ f i ∧ f k) :
    ∀ k ∈ heads, k ≠ h ∧ slot a order k ≠ some h := by
  intro k seen
  obtain ⟨f, hist, waiting, running⟩ := observed k seen
  have distinct : slot a order k ≠ some h := by
    intro eq
    exact other (exclusive order hist _ _ _ waiting running held eq ▸ seen)
  refine ⟨?_, distinct⟩
  rintro rfl
  exact distinct (by rw [slot, (owner order held).1]; rfl)

/- A call returns, the parent calls again and a peer task starts.
    The older child still has the same parent link. -/
example (task : (a.kind 1).parent = none) (first : a.kind 2 = .Call 1)
    (second : a.kind 3 = .Call 1) (peer : (a.kind 4).parent = none) :
    ∃ f, History a f ∧ f 3 ∧ f 4 ∧ ¬f 2 ∧ ¬f 1 := by
  have one := History.start (a := a) .empty task (by simp)
  have two := History.enter one (.inl rfl) first
  have back := History.resume (parent := 1) two (.inl rfl)
    (by rw [Release.recipient, first]; rfl)
  have three := History.enter back (.inl rfl) second
  have four := History.start three peer (by
    intro j mem
    simp [handoff] at mem
    rcases mem with rfl | ⟨_, rfl | ⟨_, rfl | ⟨_, rfl⟩⟩⟩ <;> decide)
  exact ⟨_, four, by simp [handoff], by simp, by simp [handoff], by simp [handoff]⟩

end Runvil.Admission.Focus
