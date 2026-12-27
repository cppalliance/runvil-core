import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Arrive

namespace Runvil.Extracted
variable {A I : Type}

/-- Only an open tool call grants its own chain and file access. -/
theorem asking_exact (t : EffectTable (Entries A) I) (i : UInt64) :
    t.asking i = .ok (match t.outstanding[i]? with
      | some (some ⟨owner, .ToolCall tool⟩) => .Awaited owner tool.access tool.changes_files
      | some none => .Orphaned
      | _ => .NotACall) := by
  unfold EffectTable.asking Lib.get
  cases t.outstanding[i]? with
  | none => rfl
  | some entry =>
    cases entry with
    | none => rfl
    | some w => cases w with | mk c r => cases r <;> rfl

/-- A tool's owner needs its execution identity back for cleanup.
    All seven continuation kinds leave an unpaid entry. -/
theorem orphan_open (t : EffectTable (Entries A) I) (i : UInt64) (w : Waiting A)
    (found : t.outstanding[i]? = some (some w)) :
    t.orphan i = .ok ((match w.resume with
      | .ToolCall tool => some (w.chain, tool.access.id)
      | _ => none), { t with
        outstanding := t.outstanding.insert i none
        withdrawn := t.withdrawn.push i }) := by
  unfold EffectTable.orphan Lib.getMut
  rw [found]
  cases w with | mk c r => cases r <;> rfl

theorem orphan_missing (t : EffectTable (Entries A) I) (i : UInt64)
    (missing : t.outstanding[i]? = none) :
    t.orphan i = .ok (none, t) := by
  unfold EffectTable.orphan Lib.getMut
  rw [missing]
  rfl

theorem orphan_repeated (t : EffectTable (Entries A) I) (i : UInt64)
    (orphan : t.outstanding[i]? = some none) :
    t.orphan i = .ok (none, { t with outstanding := t.outstanding.insert i none }) ∧
    ∀ j : UInt64, (t.outstanding.insert i none)[j]? = t.outstanding[j]? := by
  constructor
  · unfold EffectTable.orphan Lib.getMut
    rw [orphan]
    rfl
  · intro j
    rw [Std.HashMap.getElem?_insert]
    by_cases h : i = j
    · subst j
      simp [orphan]
    · simp [h]

/-- Between withdrawal and the answer, a file request sees an orphan,
    and all other lookups still find their original values. -/
theorem orphan_isolated (t : EffectTable (Entries A) I) (i : UInt64) (w : Waiting A)
    (found : t.outstanding[i]? = some (some w)) :
    ∃ release t', t.orphan i = .ok (release, t') ∧ t'.asking i = .ok .Orphaned ∧
      t'.all_answered = .ok false ∧
      ∀ j, j ≠ i → t'.outstanding[j]? = t.outstanding[j]? := by
  refine ⟨_, _, orphan_open t i w found, ?_, ?_, ?_⟩
  · rw [asking_exact]
    simp
  · simp [EffectTable.all_answered, Lib.isEmpty]
  · intro j ne
    simp [Std.HashMap.getElem?_insert, Ne.symm ne]

end Runvil.Extracted
