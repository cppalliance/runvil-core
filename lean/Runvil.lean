import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Model
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Ending
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Arrive
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Awaited
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Issue
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Orphan
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Report
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Teardown
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Admission
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Dispatch
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Resume
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Drain
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Withdrawal
import Runvil.«crates-engine».«runvil-markdown».src.Selector
import Runvil.«crates-engine».«runvil-vfs».src.Traits
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Tasks
import Lean.Elab.Command
import Lean.Util.CollectAxioms

open Runvil Runvil.Table Runvil.Extracted

-- Check the transitive dependencies of each guarantee, including imported proofs.
run_cmd do
  for claim in [
      ``next_monotone, ``fresh, ``outstanding_iff, ``issue_until_answer, ``duplicate_unknown,
      ``withdrawn_never_awaited, ``teardown_withdrawals, ``done_iff_all_answered,
      ``done_requires_answer, ``hashMap_removes, ``arrive_refines, ``issue_exact,
      ``issue_refines, ``round_exact, ``counter_boundary, ``asking_exact, ``orphan_open,
      ``orphan_missing, ``orphan_repeated, ``orphan_isolated, ``orphan_loop_spec,
      ``queries_read_only, ``awaited_by_spec, ``awaited_round_spec,
      ``orphaned_lookup, ``orphan_all_spec, ``keep_exact, ``take_step_exact,
      ``reported_iff, ``report_sorted, ``all_answered_iff, ``poll_refines,
      ``withdrawal_iff, ``step_clears_report, ``withdrawals_increasing, ``reported_orphan,
      ``Dispatch.done_ignores_reply, ``Dispatch.applies_iff, ``Dispatch.orphaned_discarded,
      ``Dispatch.unknown_ends_running, ``Dispatch.extracted_routing,
      ``Dispatch.duplicate_ends_running, ``Dispatch.failed_application_tears_down,
      ``Dispatch.first_result_wins, ``Dispatch.completion_iff,
      ``Router.done_unchanged, ``Router.discard, ``Router.unknown, ``Router.awaited,
      ``Router.completion_after_teardown,
      ``Admission.plan_order, ``Admission.plan_bound, ``Admission.skipped_blocked,
      ``Tasks.live_iff, ``Tasks.internal_iff, ``Tasks.idle_iff, ``Tasks.ready_iff,
      ``Tasks.phase_spec, ``Tasks.delivery, ``Selector.arithmetic_safe, ``Selector.position_iff,
      ``Traits.copy_range_exact, ``Traits.copy_range_length] do
    for dep in ← Lean.collectAxioms claim do
      unless [``propext, ``Classical.choice, ``Quot.sound].contains dep do
        throwError "{claim} depends on unexpected axiom {dep}"
