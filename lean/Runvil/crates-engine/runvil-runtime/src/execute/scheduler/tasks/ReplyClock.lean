import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.Reply

/-! Bridge a successful scope capture to the actual value passed to the
    scheduler's join hook. The owner has a live access in the same scope.
    The hook result is observable even on failure. At the handoff we can
    interpret the frozen view with VFS merge on the owner's current clock. -/
namespace Runvil.Tasks.ReplyClock
open Delivery Idle Reply Except
open Runvil.ClockView

/-- Publication, idle and delivery use the same frozen view. The child's
    live clock has already advanced. Joining the view covers its old epoch
    only, unless the owner had already observed later work. -/
theorem handoff {E : Type} (s : Join.State E) (h : Join.Hooks E)
    (task : TaskId) (text : String) (e : Entry E) (child : ChainIndex)
    (exec : UInt64) (scope : Scope) (o c saved live : View) (shared : Bool)
    (found : s.tasks.entries task = some e) (running : e.state = .Running)
    (backed : e.backing = .Chain child exec) (identity : c.id = exec.toNat)
    (room : s.tasks.next_idle.toNat + 1 < 2^64)
    (captured : ClockView.capture (some c) = some (saved, live))
    (replyAt : scope exec = some saved)
    (same : shared → o.seen = c.seen) (valid : sound c)
    (distinct : o.id ≠ c.id) (early : read o c.id ≤ c.own) :
    let value := published e text (some scope)
    let posted := s.tasks.put task value
    let ready := awaiting task e text (some scope) s
    let slot := { paused posted value with reply_clock := none }
    let cleared := ready.tasks.put task slot
    reply s.tasks task text (some scope) = ok (some e.owner, posted) ∧
    idle posted task = ok ready.tasks ∧
    Join.deliver h ready task =
      (h.joinSnapshot { ready with tasks := cleared } e.owner saved).map (fun _ =>
        (⟨task, ok text⟩, { ready with tasks := cleared.put task (consumed slot (ok text)) })) ∧
    read (merge o saved shared) exec.toNat = c.own ∧
    read (merge o saved shared) exec.toNat < read live exec.toNat := by
  let v := published e text (some scope)
  let a := s.tasks.put task v
  let r := awaiting task e text (some scope) s
  have post : a.entries task = some v := by simp [a, Arena.put, write]
  have atRest : r.tasks.entries task = some (paused a v) := by
    simp [r, awaiting, park, Arena.put, write, a, v]
  have savedAt : (paused a v).reply_clock = some saved := by
    simp [paused, v, published, backed, replyAt]
  refine ⟨publish _ _ _ _ _ found running, idle_running a task v post running room,
    Join.deliver_captured h r task (paused a v) (ok text) saved atRest
      (by simp [paused]) rfl savedAt, ?_⟩
  rw [← identity]
  exact reply_boundary o c shared same valid distinct early captured

end Runvil.Tasks.ReplyClock
