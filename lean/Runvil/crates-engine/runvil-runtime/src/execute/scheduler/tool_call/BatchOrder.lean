import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tool_call.BatchCompletion

/-! Compare delivering an arbitrary permutation of the issued callbacks
    with collecting a single list in call order. As in BatchCompletion,
    assume the owner stays parked until handoff, with no cancellation.
    A dispatch failure, if any, occupies one last slot with no callback. -/

namespace Runvil.BatchOrder

open ToolCall BatchCompletion

variable {E R A : Type}

abbrev Results (E R : Type) := List (Except E R)

/-- Each callback delivers its own converted answer. Return none if a
    callback is missing its input, is refused, or follows an early send. -/
def deliver (s : State E R A) (i : UInt32) (results : Results E R) :
    List Nat → Option (Check E R A)
  | [] => some (finish s i)
  | j :: js =>
    let current := finish s i
    match current.action, results[j]? with
    | .wait, some result =>
      match fill current.state i j result with
      | (.ok target, next) => deliver next target results js
      | _ => none
    | _, _ => none

private theorem overwrite (s : State E R A) (i : UInt32)
    (xs ys : Batch E R) (n m : Nat) :
    updated (updated s i xs n) i ys m = updated s i ys m := by
  simp [updated]
  funext j
  split <;> simp_all

private theorem remaining (s : State E R A) (i : UInt32)
    (results : Results E R) (order : List Nat) (xs : Batch E R)
    (unique : order.Nodup)
    (bounds : ∀ j ∈ order, j < results.length)
    (slots : ∀ k, xs[k]? = if k ∈ order then some none else results[k]?.map some)
    (valid : xs.countP Option.isNone = order.length) :
    deliver (updated s i xs order.length) i results order =
      some ⟨updated s i [] 0, .send i (collect results), 1⟩ := by
  induction order generalizing xs with
  | nil =>
    have full : xs = results.map some := by
      apply List.ext_getElem?
      intro k
      simpa using slots k
    subst xs
    simp [deliver, finish, updated]
    funext j
    split <;> simp_all
  | cons j js ih =>
    have here : xs[j]? = some none := by simp [slots]
    have h := bounds j (by simp)
    have inRange := (List.getElem?_eq_some_iff.mp here).choose
    obtain ⟨fresh, nodup⟩ := List.nodup_cons.mp unique
    let start := updated s i xs (j :: js).length
    have parked : (start.chains i).parked = some (.Batch xs (j :: js).length) := by
      simp [start, updated]
    have wait := partial_batch start i xs _ parked valid (List.mem_of_getElem? here)
    have accept := open_slot parked here valid results[j]
    have next := (decrement here valid results[j]).2
    have slots' : ∀ k, (xs.set j (some results[j]))[k]? =
        if k ∈ js then some none else results[k]?.map some := by
      intro k
      by_cases eq : j = k
      · subst k
        rw [List.getElem?_set_self inRange]
        simp [fresh, h]
      · rw [List.getElem?_set_ne eq, slots]
        simp [Ne.symm eq]
    unfold start at wait accept
    simp only [deliver, wait, List.getElem?_eq_getElem h, accept]
    rw [overwrite]
    exact ih _ nodup (fun k hk => bounds k (by simp [hk])) slots' next

/-- Every permutation reaches the same handoff with exactly the same state.
    This includes empty batches and a dispatch failure after an issued prefix. -/
theorem any_order (s : State E R A) (i : UInt32) (issued : Results E R)
    (failure : Option E) (order : List Nat) (all : order.Perm (List.range issued.length)) :
    let start := batch (R := R) issued.length failure
    let results := issued ++ failure.toList.map Except.error
    deliver (updated s i start.1 start.2) i results order =
      some ⟨updated s i [] 0, .send i (collect results), 1⟩ := by
  have covered (j : Nat) : j ∈ order ↔ j < issued.length :=
    all.mem_iff.trans List.mem_range
  obtain ⟨valid, count, _⟩ := dispatch_invariant (R := R) issued.length failure
  have size : order.length = issued.length := by simpa using all.length_eq
  dsimp only
  rw [show (batch (R := R) issued.length failure).2 = order.length from count.trans size.symm]
  apply remaining _ _ _ _ _ (all.nodup_iff.mpr List.nodup_range)
  · intro j hj
    have := (covered j).mp hj
    simp only [List.length_append]
    omega
  · intro k
    by_cases h : k < issued.length
    · simp [batch, List.getElem?_append, covered, h]
    · simp [batch, List.getElem?_append, covered, h, Option.map_map, Function.comp_def]
  · exact valid.trans (count.trans size.symm)

end Runvil.BatchOrder
