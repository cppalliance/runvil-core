import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.admission.Release
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.admission.Counters
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.chain.Arena

/-! Compose the extracted arena push with the admission view. The view
    retains only immutable frame metadata and task owners. Unused indices
    are padded with roots. The caller supplies a valid parent index and a
    fresh task key for each spawn. Other scheduler changes must preserve
    existing links. A push refusal installs no metadata. -/
namespace Runvil.Admission.Growth
open ChainCapacity (Reachable)
abbrev Store := ChainCapacity.Arena

private def empty : Arena := ⟨fun _ => ⟨.Root, [], 1⟩, fun _ => none⟩

inductive Start where
  | root
  | call (parent : UInt32)
  | spawn (owner : UInt32) (task : List UInt32)

def frame (g : Arena) (limit : Nat) : Start → Frame
  | .root => ⟨.Root, [0], limit⟩
  | .call parent => ⟨.Call parent, (g.chains parent).task, limit⟩
  | .spawn _ task => ⟨.Task, task, limit⟩

def allowed (s : Store) (g : Arena) : Start → Prop
  | .root => s.chains = []
  | .call parent => parent.toNat < s.chains.length
  | .spawn owner task => owner.toNat < s.chains.length ∧ g.tasks task = none

def install (g : Arena) (k : Start) (limit : Nat) (i : UInt32) : Arena where
  chains j := if j = i then frame g limit k else g.chains j
  tasks key := match k with
    | .spawn owner task => if key = task then some owner else g.tasks key
    | _ => g.tasks key

inductive History : Store → Arena → Prop where
  | start {s} : ChainCapacity.Arena.new = .ok s → History s empty
  | added {s g t k limit i} : History s g → allowed s g k →
      s.push (frame g limit k).task = .ok (.ok i, t) → History t (install g k limit i)
  | refused {s g t key e} : History s g → s.push key = .ok (.error e, t) → History t g

structure Valid (s : Store) (g : Arena) : Prop where
  reachable : Reachable s
  earlier : Earlier g
  outside : ∀ i : UInt32, s.chains.length ≤ i.toNat → (g.chains i).kind = .Root
  linked : ∀ i, (g.chains i).kind = .Task → ∃ p, g.tasks (g.chains i).task = some p
  identity : ∀ i : UInt32, i.toNat < s.chains.length →
    s.chains[i.toNat]? = some (g.chains i).task

variable {s t : Store} {g : Arena} {k : Start} {i : UInt32} {limit : Nat}

private theorem enclosing (a : Arena) (j : UInt32) :
    a.enclosing j = match (a.chains j).kind with
      | .Root => none
      | .Call p => some p
      | .Task => a.tasks (a.chains j).task := rfl

/-- Registering a new task key cannot redirect an existing task's owner.
    For a call, the task key plays no part in resolving its parent. -/
private theorem stable (v : Valid s g) (ok : allowed s g k) (j : UInt32) (other : j ≠ i) :
    (install g k limit i).enclosing j = g.enclosing j := by
  simp only [enclosing, install, ite_eq_right other]
  cases kind : (g.chains j).kind with
  | Root | Call => rfl
  | Task =>
    obtain ⟨p, old⟩ := v.linked j kind
    cases k with
    | spawn owner task =>
      have different : (g.chains j).task ≠ task := by
        intro eq
        rw [eq, ok.2] at old
        contradiction
      simp [different]
    | _ => rfl

private theorem added (v : Valid s g) (ok : allowed s g k)
    (push : s.push (frame g limit k).task = .ok (.ok i, t)) :
    Valid t (install g k limit i) := by
  obtain ⟨fresh, here, prev⟩ := ChainCapacity.fresh v.reachable _ _ push
  have size : t.chains.length = i.toNat + 1 := by
    rw [ChainCapacity.push_exact _ _ (Nat.le_of_eq (ChainCapacity.bounded v.reachable).1)] at push
    split at push <;> cases push
    simp [fresh]
  refine ⟨.step v.reachable push, ?_, ?_, ?_, ?_⟩
  · intro j p edge
    by_cases same : j = i
    · subst j
      cases k <;> simp [enclosing, install, frame, allowed] at edge ok
      all_goals cases edge; omega
    rw [stable v ok j same] at edge
    exact v.earlier j p edge
  · intro j hj
    have other : j ≠ i := by intro eq; subst j; omega
    simpa [install, other] using v.outside j (by omega)
  · intro j kind
    by_cases same : j = i
    · subst j
      cases k <;> simp [install, frame] at kind ⊢
    simp only [install, ite_eq_right same] at kind ⊢
    obtain ⟨p, old⟩ := v.linked j kind
    cases k <;> simp [old]
    split <;> simp
  · intro j hj
    by_cases same : j = i
    · subst j; simpa [install] using here
    have lt : j.toNat < i.toNat := by
      have ne := mt UInt32.toNat_inj.mp same
      omega
    simpa [install, same] using (prev j.toNat lt).trans (v.identity j (by omega))

theorem invariant (hist : History s g) : Valid s g := by
  induction hist with
  | @start s start =>
    have zero : s.chains = [] := by cases start; rfl
    exact ⟨.start start, fun _ _ h => by contradiction, fun _ _ => rfl,
      fun _ h => by contradiction, fun _ h => by simp [zero] at h⟩
  | added _ ok push ih => exact added ih ok push
  | refused _ push ih =>
    rw [ChainCapacity.push_exact _ _ (Nat.le_of_eq (ChainCapacity.bounded ih.reachable).1)] at push
    split at push <;> cases push
    exact ih

/-- The same finite enumeration used by ChainArena::iter. -/
def indices (s : Store) := (List.range s.chains.length).map UInt32.ofNat

theorem members (hist : History s g) (j : UInt32) :
    j ∈ indices s ↔ j.toNat < s.chains.length := by
  have bound := (ChainCapacity.bounded (invariant hist).reachable).2
  constructor
  · intro mem
    obtain ⟨n, h, rfl⟩ := List.mem_map.mp mem
    have lt := List.mem_range.mp h
    rw [UInt32.toNat_ofNat', Nat.mod_eq_of_lt (by omega)]
    exact lt
  · exact fun lt => List.mem_map.mpr ⟨_, List.mem_range.mpr lt, UInt32.ofNat_toNat⟩

private theorem distinct (hist : History s g) : (indices s).Nodup := by
  have bound := (ChainCapacity.bounded (invariant hist).reachable).2
  rw [indices, List.Nodup, List.pairwise_map, List.pairwise_iff_getElem]
  intro j k hj hk lt
  simp only [List.length_range] at hj hk
  simp only [List.getElem_range]
  intro equal
  have same := congrArg UInt32.toNat equal
  rw [UInt32.toNat_ofNat', UInt32.toNat_ofNat', Nat.mod_eq_of_lt (by omega),
    Nat.mod_eq_of_lt (by omega)] at same
  omega

theorem complete (hist : History s g) (j p : UInt32) (call : g.kind j = .Call p) :
    j ∈ indices s := by
  rw [members hist]
  apply Nat.lt_of_not_le
  intro outside
  change (g.chains j).kind = .Call p at call
  rw [(invariant hist).outside j outside] at call
  contradiction

/-- Growth discharges the earlier-parent and finite-enumeration premises
    of cancellation. No cancellation needs more indices than the arena. -/
theorem cancellation (hist : History s g) (r : UInt32)
    (valid : r.toNat < s.chains.length) (root : (g.kind r).parent = none) :
    let walk := Release.visits g (invariant hist).earlier (indices s) r
    walk.Nodup ∧ (∀ j, j ∈ walk ↔ Within g j r) ∧
      (walk.flatMap (Release.children g (indices s))).length < s.chains.length := by
  have order := (invariant hist).earlier
  refine ⟨Release.visits_once g order _ (distinct hist) r,
    fun j => Release.visits_iff g order _ (complete hist) r j root, ?_⟩
  simpa only [indices, List.length_map, List.length_range] using
    (Release.bounded g order _ (distinct hist) r ((members hist r).mpr valid)).2

theorem counter_access (hist : History s g) :
    Counters.WithinArena (asTree g (invariant hist).earlier) s.chains.length := by
  have bound := (ChainCapacity.bounded (invariant hist).reachable).2
  exact Counters.addresses _ _ _ (by omega)

end Runvil.Admission.Growth
