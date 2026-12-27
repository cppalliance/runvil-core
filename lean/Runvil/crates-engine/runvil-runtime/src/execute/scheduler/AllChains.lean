import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Progress
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.chain.ChainProgress
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.chain.Arena

/-! A bound on one drain from work remaining in *all* live chains,
    including parked ones. The accounts are mathematical annotations
    on the scheduler state, not counters charged to a caller. Reserve
    one allowance per unused arena index, since a new task or a call
    might appear while draining. Queue growth is unrestricted. -/
namespace Runvil.AllChains
open ChainProgress Router Router.Ready Extracted

structure Account where
  cursor : Cursor
  credit : Nat

/-- A retired chain still occupies its arena slot. -/
abbrev Slot := Option Account

def cost (d : Doc) : Slot → Nat
  | none => 0
  | some a => remaining d a.cursor + a.credit + 1

def total (d : Doc) (xs : List Slot) := (xs.map (cost d)).sum

/-- Other chains can be woken or aborted. Neither operation advances
    their cursors or gives them additional yield or jump credit. -/
inductive Others : List Slot → List Slot → Prop where
  | nil : Others [] []
  | keep {xs ys} (x : Slot) : Others xs ys → Others (x :: xs) (x :: ys)
  | retire {xs ys x} : Others xs ys → Others (some x :: xs) (none :: ys)

theorem Others.cost_le {xs ys} (h : Others xs ys) (d : Doc) :
    ys.length = xs.length ∧ total d ys ≤ total d xs := by
  induction h with
  | nil => exact ⟨rfl, Nat.le_refl _⟩
  | keep _ _ ih | retire _ ih =>
    simp only [List.length_cons, total, List.map_cons, List.sum_cons, cost] at ih ⊢
    omega

/-- The popped chain either retires (including on recovered failure)
    or makes one cursor transition with its own remaining credit. -/
inductive Served (d : Doc) : Slot → Slot → Prop where
  | retire (a : Account) : Served d (some a) none
  | run {s t left right} (input : Turn) :
      turn d s input = .ok (some t) → extra d s input + right ≤ left →
      Served d (some ⟨s, left⟩) (some ⟨t, right⟩)

theorem Served.spent {d a b} (h : Served d a b) : cost d b + 1 ≤ cost d a := by
  cases h with
  | retire => simp [cost]
  | run _ moved paid =>
    have work := ChainProgress.progress _ _ _ _ moved
    simp only [cost]
    omega

/-- The old slice is split at the actual ID popped by the scheduler.
    New chains start at the end, under a uniform initial allowance. -/
inductive Worker (d : Doc) (allowance : Nat) (id : UInt32) : List Slot → List Slot → Prop where
  | apply {a b xs ys us vs fresh} :
      xs.length = id.toNat → Others xs ys → Served d a b → Others us vs →
      (∀ x ∈ fresh, cost d x ≤ allowance) →
      Worker d allowance id (xs ++ a :: us) ((ys ++ b :: vs) ++ fresh)

structure Book where
  arena : ChainCapacity.Arena
  reachable : ChainCapacity.Reachable arena
  slots : List Slot
  aligned : slots.length = arena.chains.length

def Book.left (b : Book) (d : Doc) (allowance : Nat) :=
  total d b.slots + (2^32 - 1 - b.slots.length) * allowance

private theorem fresh_le (d : Doc) (m : Nat) (xs : List Slot)
    (bounded : ∀ x ∈ xs, cost d x ≤ m) : total d xs ≤ xs.length * m := by
  induction xs with
  | nil => simp [total]
  | cons x xs ih =>
    have tail := ih (fun y hy => bounded y (List.mem_cons_of_mem _ hy))
    have head := bounded x (by simp)
    simp only [total, List.map_cons, List.sum_cons, List.length_cons, Nat.succ_mul] at tail ⊢
    omega

/-- Even if this turn starts several new chains, it consumes one unit
    of total work. The arena bound pays for all their initial cursors. -/
theorem spent {a b : Book} {d m i} (work : Worker d m i a.slots b.slots) :
    b.left d m + 1 ≤ a.left d m := by
  have capacity := (ChainCapacity.bounded b.reachable).2
  rw [← b.aligned] at capacity
  unfold Book.left
  generalize a.slots = before at work ⊢
  generalize b.slots = after at work capacity ⊢
  cases work with
  | @apply x y xs ys us vs fresh _ left head right bound =>
    obtain ⟨sizeL, spentL⟩ := left.cost_le d
    obtain ⟨sizeR, spentR⟩ := right.cost_le d
    have used := head.spent
    have born := fresh_le d m fresh bound
    simp only [List.length_append, List.length_cons, sizeL, sizeR] at capacity ⊢
    have split : 2^32 - 1 - (xs.length + (us.length + 1)) =
        2^32 - 1 - (xs.length + (us.length + 1) + fresh.length) + fresh.length := by omega
    rw [split, Nat.add_mul]
    simp only [total, List.map_append, List.map_cons, List.sum_append, List.sum_cons] at *
    omega

variable {A I S L F : Type}

/-- S can be enriched with ghost credits. The linked book retains
    the actual arena order and all live cursors, including suspended ones. -/
structure Policy (S : Type) where
  doc : Doc
  allowance : Nat
  book : S → Book

variable (p : Policy S) (q : Queue A I S L F)

def worked (id : UInt32) (a b : Machine A I S L F) :=
  Worker p.doc p.allowance id (p.book a.rest.other).slots (p.book b.rest.other).slots

/-- Required links only for callbacks reached on a continuing path.
    Admission changes availability but no cursor. The error path includes
    both the failing step and its recovery. -/
structure Linked (s : Machine A I S L F) : Prop where
  admit : ∀ t, s.rest.ready = [] → q.admit s = .ok (.ok (), t) →
    p.book t.rest.other = p.book s.rest.other
  step : ∀ i t, s.rest.ready.head? = some i →
    q.runChain {s with rest.ready := s.rest.ready.tail} i = .ok (.ok none, t) →
    worked p i s t
  recover : ∀ i m e t, s.rest.ready.head? = some i →
    q.runChain {s with rest.ready := s.rest.ready.tail} i = .ok (.error e, m) →
    q.failChain m i (.error e) = .ok (none, t) → worked p i s t

/-- An empty queue may cost one admission attempt before the next
    chain turn. In particular, a lone blocked slot cannot induce a spin. -/
def rank (s : Machine A I S L F) :=
  2 * (p.book s.rest.other).left p.doc p.allowance + (if s.rest.ready.isEmpty then 1 else 0)

private theorem head_cost {s t : Machine A I S L F} {i} (run : worked p i s t) :
    rank p t + 1 ≤ rank p s := by
  have paid := spent (a := p.book s.rest.other) (b := p.book t.rest.other) run
  unfold rank
  split <;> split <;> omega

theorem decreases {s t : Machine A I S L F} (before after : Bool) (links : Linked p q s)
    (tickAgain : tick q before after s = .ok (.again t)) :
    rank p t + 1 ≤ rank p s := by
  simp only [tick, bind, Except.bind] at tickAgain
  repeat' first | contradiction | split at tickAgain
  all_goals cases tickAgain
  · rename_i front _ pair admitted _ _ approved ready
    have empty : s.rest.ready = [] := by simpa using front
    rw [show s.rest.ready.tail = s.rest.ready by rw [empty]; rfl] at admitted
    have same := links.admit pair.2 empty (by rw [admitted, ← approved])
    simp [rank, ready, empty, same]
  · rename_i i front _ pair called _ _ ok
    apply head_cost p (i := i)
    exact links.step i pair.2 front (by rw [called, ← ok])
  · rename_i i front _ pair called _ err bad _ _ result handled _ ok
    apply head_cost p (i := i)
    exact links.recover i pair.2 err result.2 front (by rw [called, ← bad]) (by rw [handled, ← ok])

variable (reads : Progress.Reads) (initial : Machine A I S L F)

def Accounts : Prop :=
  ∀ n s b, Progress.Prefix q reads initial n s b → Linked p q s

theorem cost_bound (links : Accounts p q reads initial)
    {n s b} (run : Progress.Prefix q reads initial n s b) :
    n + rank p s ≤ rank p initial := by
  induction run with
  | empty => simp
  | more prior step ih =>
    have consumed := decreases p q _ _ (links _ _ _ prior) step
    omega

/-- No aggregate bound on ready insertions and no scheduling fairness
    premise. The final cancellation, failure, or quiet stop costs one turn. -/
theorem drain (links : Accounts p q reads initial) (returns : Progress.Returning q reads initial) :
    ∃ final, Progress.StopsBy q reads initial (rank p initial + 1) final := by
  have reach (k : Nat) : (∃ s b, Progress.Prefix q reads initial k s b) ∨
      ∃ final, Progress.StopsBy q reads initial k final := by
    induction k with
    | zero => exact .inl ⟨_, _, .empty⟩
    | succ k ih =>
      rcases ih with ⟨s, b, prior⟩ | ⟨t, n, s, b, prior, lt, last⟩
      · cases result : Progress.turn q reads k s with
        | error e => cases e; exact (returns k s b prior result).elim
        | ok out =>
          cases out with
          | again => exact .inl ⟨_, _, .more prior result⟩
          | stop => exact .inr ⟨_, k, _, _, prior, Nat.lt_succ_self _, result⟩
      · exact .inr ⟨t, n, s, b, prior, by omega, last⟩
  apply (reach _).resolve_left
  rintro ⟨s, b, prior⟩
  have bound := cost_bound p q reads initial links prior
  omega

/-- A continuing poll with successful delivery returns a value. An
    ending drain can still have unpaid effects and return Pending. -/
theorem poll {P E V W : Type} (d : Handoff.Host A P E S L F V W)
    (queue : Queue A (Issued P E) S L F)
    (before start : Handoff.MachineState A P E S L F)
    (active : before.phase = .Running) (delivered : d.deliver before = .ok (.ok (), start))
    (still : start.phase = .Running)
    (links : Accounts p queue reads start) (returns : Progress.Returning queue reads start)
    (cleanup : ∀ final, Quiet final → ∀ err,
      ∃ result, finish d.life final (.error err) = .ok result) :
    ∃ out next,
      Public.step (Progress.driver d queue reads (rank p start + 1)) ⟨before⟩ = .ok (out, next) := by
  obtain ⟨final, stopped⟩ := drain p queue reads start links returns
  exact Progress.poll_returns d active delivered still stopped (cleanup final stopped.drained.2)

end Runvil.AllChains
