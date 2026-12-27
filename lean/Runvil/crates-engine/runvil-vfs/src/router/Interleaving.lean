import Runvil.«crates-engine».«runvil-vfs».src.router.MountCache
import Runvil.«crates-engine».«runvil-vfs».src.router.Close

/-! Projection of a single RoutingAccess up to close. Each request
    carries its already resolved mount prefix, acquisition outcome if
    needed and backend operation. A session here is the state local to
    one map entry. This says nothing about external storage shared by
    different backends. Assume serialized calls and BTreeMap point updates.
    The action and result history is a proof observation only. -/
namespace Runvil.Vfs.Interleaving
open MountCache
variable {S E R : Type}

abbrev Cache (S : Type) := String → Option S
abbrev Call (S E R : Type) := String × Request S E R
abbrev Log (S E R : Type) := List (String × Step S E R)

def selectKey (key : String) (items : List (String × α)) : List α :=
  items.filterMap (fun (k, v) => if key = k then some v else none)

def update (c : Cache S) (key : String) (slot : Option S) : Cache S :=
  fun k => if k = key then slot else c k

variable (translate : String → E → E)

def run (c : Cache S) : List (Call S E R) → Cache S × Log S E R
  | [] => (c, [])
  | (key, acquire, op) :: rest =>
    let one := access (translate key) (c key) acquire op
    let tail := run (update c key one.slot) rest
    (tail.1, (key, one) :: tail.2)

def alone (key : String) (slot : Option S) :
    List (Request S E R) → Option S × List (Step S E R)
  | [] => (slot, [])
  | (acquire, op) :: rest =>
    let one := access (translate key) slot acquire op
    let tail := alone key one.slot rest
    (tail.1, one :: tail.2)

/-- Replay of just one mount sees exactly the same session, translated
    replies and sequence of cache actions as the interleaved router.
    No success assumption is made about acquisitions or invocations. -/
theorem projection (key : String) (c : Cache S) (xs : List (Call S E R)) :
    let out := run translate c xs
    (out.1 key, selectKey key out.2) =
      alone translate key (c key) (selectKey key xs) := by
  induction xs generalizing c with
  | nil => rfl
  | cons x xs ih =>
    obtain ⟨k, a, op⟩ := x
    let next := update c k (access (translate k) (c k) a op).slot
    have step := ih next
    by_cases same : key = k
    · subst k
      have hit : next key = (access (translate key) (c key) a op).slot := by simp [next, update]
      rw [hit] at step
      have result := congrArg (fun p => (p.1, access (translate key) (c key) a op :: p.2)) step
      simpa [run, selectKey, alone, next] using result
    · have other : next key = c key := by simp [next, update, same]
      rw [other] at step
      simpa [run, selectKey, same, next] using step

private theorem actions (key : String) (slot : Option S) (xs : List (Request S E R)) :
    let out := alone translate key slot xs
    (out.1, out.2.flatMap Step.trace) = history (translate key) slot xs := by
  induction xs generalizing slot with
  | nil => rfl
  | cons x xs ih =>
    obtain ⟨a, op⟩ := x
    let one := access (translate key) slot a op
    have step := ih one.slot
    have result := congrArg (fun p => (p.1, one.trace ++ p.2)) step
    simpa [one, alone, history] using result

/-- Hits, retries and failed operations at other prefixes cannot induce
    a second key clone or replace an existing session. -/
theorem copies (key : String) (c : Cache S) (xs : List (Call S E R)) :
    let out := run translate c xs
    let trace := (selectKey key out.2).flatMap Step.trace
    trace.count .copyKey + (c key).isSome.toNat = (out.1 key).isSome.toNat ∧
    trace.count .copyKey * key.utf8ByteSize ≤ key.utf8ByteSize := by
  have eq := actions translate key (c key) (selectKey key xs)
  dsimp only at eq
  rw [← projection] at eq
  have count := balance (translate key) (c key) (selectKey key xs)
  have cost := copied_bytes (translate key) key (c key) (selectKey key xs)
  rw [← eq] at count cost
  exact ⟨count, cost⟩

private theorem gained (key : String) (slot : Option S) (xs : List (Request S E R)) :
    (alone translate key slot xs).1.isSome =
      (slot.isSome || xs.any (fun request => request.1.isOk)) := by
  induction xs generalizing slot with
  | nil => simp [alone]
  | cons x xs ih =>
    obtain ⟨a, op⟩ := x
    simp only [alone, ih, List.any_cons]
    cases slot with
    | some => simp [hit]
    | none => cases a <;> rfl

/-- A fresh routing session acquires one cleanup obligation exactly
    when a miss succeeds. The acquisition may be followed by an error
    on every operation. Cache traversal at close supplies one record
    per installed prefix, in the map's iteration order. -/
theorem released (key : String) (xs : List (Call S E R))
    (cache : List (Close.Session String E)) (ok : Close.registered cache)
    (unique : (cache.map Close.Session.key).Nodup)
    (same : ∀ k, k ∈ cache.map Close.Session.key ↔
      ((run translate (fun _ => none) xs).1 k).isSome = true) :
    let out := run translate (fun _ => none) xs
    let count := ((Close.close cache).2.2.filterMap Close.releasedKey).count key
    count = ((selectKey key out.2).flatMap Step.trace).count .copyKey ∧
      count = ((selectKey key xs).any (fun request => request.1.isOk)).toNat ∧
      Close.close (Close.close cache).1 = ([], none, []) := by
  obtain ⟨count, empty⟩ := Close.exactly_once cache key ok unique
  have copied := (copies translate key (fun _ => none) xs).1
  have found := gained translate key none (selectKey key xs)
  rw [← projection translate key (fun _ => none) xs] at found
  simp only [Option.isSome_none, Bool.false_or] at found
  simp only [Option.isSome_none, Bool.toNat_false, Nat.add_zero] at copied
  simp only [same, found] at count
  dsimp only
  rw [count, copied, found]
  cases (selectKey key xs).any (fun request => request.1.isOk) <;> simp [empty]

end Runvil.Vfs.Interleaving
