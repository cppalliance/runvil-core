import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Step
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Teardown

namespace Runvil.Router
open Runvil.Extracted Runvil.Finished

variable {A I S L F V W : Type}

/-- The step that decides the result reports withdrawals immediately.
    Only a later step that starts in Ending needs to retain new deliveries. -/
theorem step_decides (h : Driver A I S L F V W) (s final : State A I S L F)
    (r : Outcome L F) (advanceOk : advance h s = .ok final) (phase : final.phase = .Ending r) :
    step h s = .ok (if final.effects.outstanding.isEmpty then done h final r
      else pending h final (h.mainReader final.rest).isSome) := by
  cases final with
  | mk t p rest =>
    change p = _ at phase
    subst p
    rw [step, advanceOk]
    exact publish_ending h ⟨t, .Ending r, rest⟩ r (h.mainReader rest).isSome rfl

/-- The teardown proof only needs a projection of the scheduler. In particular
    the emitter and its post-report stamp state remain in the richer state S. -/
def project (view : S → Teardown.Rest A) (s : State A I S L F) :
    Teardown.State A I (Diagnostic L F) := ⟨s.effects, s.phase, view s.rest⟩

/-- Link the extracted teardown and result gates. Even an otherwise
    successful completion that runs out of stamps while reporting its
    terminal event must withdraw all work and finish with code 706. -/
theorem shutdown_limit (h : Lifecycle A I S L F) (view : S → Teardown.Rest A)
    (s settled torn : State A I S L F) (result : Outcome L F) (running : s.phase = .Running)
    (tasks : h.terminateTasks s = .ok settled) (cleanup : h.teardown settled = .ok torn)
    (linked : Teardown.teardown (project view settled) = .ok (project view torn))
    (exhausted : h.exhausted (h.report torn.rest result.isOk) = true) :
    ∃ final cause, finish h s result = .ok final ∧ final.phase = .Ending cause ∧
      finished cause = .error { h.failure with code := 706 } ∧
      final.effects.has_awaited = .ok false ∧
      final.effects.all_answered = settled.effects.all_answered ∧
      final.effects.issued = settled.effects.issued ∧
      final.effects.withdrawn = settled.effects.outstanding.keys.toArray ∧
      ∀ i : UInt64, final.effects.outstanding[i]? =
        if i ∈ settled.effects.outstanding then some none else none := by
  have ended := after_report h s settled torn result running tasks cleanup
  dsimp only at ended
  rw [exhausted] at ended
  exact ⟨_, _, ended, rfl, (stamp_limit_wins h.failure result).1,
    Teardown.teardown_effects linked⟩

end Runvil.Router
