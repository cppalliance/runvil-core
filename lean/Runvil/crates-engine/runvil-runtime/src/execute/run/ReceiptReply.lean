import Runvil.«crates-engine».«runvil-runtime».src.execute.Registration
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.ApplyAnswer
import Runvil.«crates-engine».«runvil-runtime».src.execute.run.Receipt

/-! Public tool-file calls. The host gives the outcome to the tool and
    sends the run just its receipt. Model a poll with no intervening work
    by the extracted effect-table drain. The public step proof in Run
    separately checks emission on an idle pass. The backend, host and
    non-receipt callbacks are external. -/
namespace Runvil.Receipts
open Extracted
open Vfs.Perform (VfsOp VfsOutcome)

inductive Payment (A : Type) where
  | receipt (result : A)
  | dropped

def Payment.reply : Payment A → Apply.Reply A
  | .receipt a => .VfsReceipt a
  | .dropped => .Dropped

abbrev Finish (A I S : Type) :=
  Apply.State A I S → Except (Apply.Failure A) String → M (Apply.State A I S)

/-- Both a file receipt (success or failure) and a drop erase just
    the matching file ID. No Lua delivery, tool close or wake occurs. -/
theorem paid (h : Apply.Handlers A I S) (finish : Finish A I S)
    (s : Apply.State A I S) (k : UInt64) (chain : UInt32) (reply : Payment A)
    (active : s.phase ≠ .Done)
    (file : s.effects.outstanding[k]? = some (some ⟨chain, .ToolVfs⟩)) :
    Public.resume (Apply.router h finish) ⟨s⟩ k reply.reply = .ok ⟨Router.paid s k⟩ := by
  rw [Public.resume, Router.awaited _ _ _ _ active _ file]
  cases reply <;> rfl

abbrev File (A P S : Type) :=
  FileRequest.State (Apply.Data A) P VfsOp S (Apply.Failure A)

abbrev Item (A P : Type) := Issued P (FileRequest.Effect (Apply.Data A) VfsOp)

def collected (s : File A P S) : File A P S :=
  {s with effects := {s.effects with issued := #[], withdrawn := #[]}}

/-- Publication returns the exact operation under a fresh ID. After
    the host replies, every lookup agrees with the table before this
    request. In particular the tool remains authorized for another file.
    Issued and withdrawal queues have been drained, and the ID counter
    stays advanced. No assumption about the opaque callback results. -/
theorem round_trip {s : File A P S} {posted : List (Item A P)}
    (base : Registration.Registered posted s.effects)
    (request : FileRequest.Hooks (Apply.Data A) P VfsOp S (Apply.Failure A))
    (h : Apply.Handlers A (Item A P) (FileRequest.Rest P S))
    (finish : Finish A (Item A P) (FileRequest.Rest P S))
    (call : UInt64) (op : VfsOp) (tool : Tool (Apply.Data A))
    (chain : UInt32) (running : s.phase = .Running)
    (openCall : s.effects.outstanding[call]? = some (some ⟨chain, .ToolCall tool⟩))
    (allowed : FileRequest.Allowed tool.changes_files op)
    (p : P) (stamp : (s.rest.chains chain).ctx = some p)
    (room : s.effects.next_effect.toNat + 1 < 2^64) (reply : Payment A) :
    let k := s.effects.next_effect
    let item : Item A P := ⟨k, p, .Vfs (.Tool call) tool.access op⟩
    k ≠ call ∧ ∃ next : File A P S,
      Public.requestFile request ⟨s⟩ call op = .ok (.ok (some k), ⟨next⟩) ∧
      next.effects.take_step = .ok ((s.effects.issued.push item,
        (report next.effects).toArray), (collected next).effects) ∧
      ∃ final : File A P S,
        Public.resume (Apply.router h finish) ⟨collected next⟩ k reply.reply = .ok ⟨final⟩ ∧
        final.phase = .Running ∧ final.rest = s.rest ∧
        final.effects.next_effect = k + 1 ∧ final.effects.issued = #[] ∧
        final.effects.withdrawn = #[] ∧
        final.effects.asking call = .ok (.Awaited chain tool.access tool.changes_files) ∧
        ∀ j : UInt64, final.effects.outstanding[j]? = s.effects.outstanding[j]? := by
  intro k item
  have fresh : s.effects.outstanding[k]? = none := (Registration.fresh base).2
  have distinct : k ≠ call := by intro eq; rw [eq, openCall] at fresh; contradiction
  have authorized : s.effects.asking call = .ok (.Awaited chain tool.access tool.changes_files) := by
    rw [asking_exact, openCall]
  have issued := FileRequest.open_call request s call op chain tool.access
    (by simp [running]) authorized allowed p stamp room
  let next : File A P S := {s with effects := {s.effects with
    next_effect := k + 1
    issued := s.effects.issued.push item,
    outstanding := s.effects.outstanding.insert k (some ⟨chain, .ToolVfs⟩)}}
  let final := Router.paid (collected next) k
  have same (j : UInt64) : final.effects.outstanding[j]? = s.effects.outstanding[j]? := by
    change ((s.effects.outstanding.insert k (some ⟨chain, .ToolVfs⟩)).erase k)[j]? = _
    by_cases eq : k = j
    · subst j; simp [fresh]
    · simp [Std.HashMap.getElem?_erase, Std.HashMap.getElem?_insert, eq]
  refine ⟨distinct, next, ?_, take_step_exact next.effects, final,
    paid h finish (collected next) k chain reply (by simp [collected, next, running])
      (by simp [collected, next]), running, rfl, rfl, rfl, rfl, ?_, same⟩
  · rw [Public.requestFile, issued]; rfl
  · rw [asking_exact, same, openCall]

/-- The host can keep a short binary read under its original allocation
    identity. The public reply uses only the returned byte count. The
    receipt payload type also permits file errors. -/
theorem range_reply {X : Type}
    (api : Vfs.Perform.Access X) (path : Vfs.Metadata.Owned) (offset len : UInt64)
    (bytes : Vfs.Perform.Vector UInt8) (ok : api (.read_range path offset len) = .ok bytes)
    (fits : bytes.items.length < 2^64)
    (h : Apply.Handlers (Except X Receipt) I S) (finish : Finish (Except X Receipt) I S)
    (s : Apply.State (Except X Receipt) I S) (k : UInt64) (chain : UInt32)
    (active : s.phase ≠ .Done)
    (file : s.effects.outstanding[k]? = some (some ⟨chain, .ToolVfs⟩)) :
    (Vfs.Perform.perform api (.ReadRange path offset len)).answer = .ok (.Bytes bytes) ∧
    ∃ n : UInt64, n.toNat = bytes.items.length ∧
      ofOutcome (.Bytes bytes) [] = (.Bytes n, [.length bytes.buffer]) ∧
      Public.resume (Apply.router h finish) ⟨s⟩ k (.VfsReceipt (.ok (.Bytes n))) =
        .ok ⟨Router.paid s k⟩ := by
  obtain ⟨returned, n, size, receipt⟩ := range api path offset len bytes ok fits
  exact ⟨returned, n, size, receipt, paid h finish s k chain (.receipt (.ok (.Bytes n))) active file⟩

end Runvil.Receipts
