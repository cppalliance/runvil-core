//! Catalog installation while several chains still own selections.

use std::sync::Arc;

use runvil_context::InferenceResponse;
use runvil_types::{
    Error, ErrorCode, InferenceMetrics, ModelBinding, ModelCatalog, ModelSelection, TokenUsage,
};

use super::super::chain::Chain;
use super::Scheduler;
use crate::execute::{EffectAnswer, EffectId};
use crate::test_support::scenario::{Scenario, StepRig, chat_answer, only_effect, test_model};
use crate::test_support::scripted_chat::text;

fn slots(scheduler: &Scheduler) -> [&Chain; 5] {
    let mut chains = scheduler.chains.iter();
    let slots = std::array::from_fn(|_| chains.next().unwrap().1);
    assert!(chains.next().is_none());
    slots
}

/// The worker's first round lets the root queue another task before the
/// worker starts its call. The last VM then follows a frameless selection.
fn suspended_run() -> (StepRig, EffectId) {
    let mut run = Scenario::sections(&[
        (
            "Main",
            "
            call('Finished')
            tasks.concurrency(1)
            local a = tasks.spawn('Worker')
            local b = tasks.spawn('Queued')
            local results = tasks.join({a, b})
            return sys.model .. ':' .. results[1].result .. ':' .. results[2].result
        ",
        ),
        ("### Finished", "return 'done'"),
        (
            "### Worker",
            "
            models.use('default', {max_tokens = 512})
            context:user('measure')
            models.loop()
            local answer = call('Leaf')
            return sys.model .. ':' .. answer
        ",
        ),
        (
            "#### Leaf",
            "context:user('pause'); models.loop(); return sys.model",
        ),
        ("### Queued", "return models.current().model_id"),
    ])
    .current_model(test_model("old"))
    .into_rig();
    let (id, _) = only_effect(run.step());
    let answer = InferenceResponse::text("old", "ok")
        .unwrap()
        .with_metrics(InferenceMetrics::new().with_usage(Some(TokenUsage::new(100, 5, 105))));
    run.resume(
        id,
        EffectAnswer::Chat(Ok((Box::new(answer), Box::new(test_model("old"))))),
    );
    let (id, _) = only_effect(run.step());
    run.set_inference_refusal(Some(Error::unavailable()));
    let [root, released, worker, queued, leaf] = slots(run.scheduler_for_test());
    assert!(released.access.is_none());
    assert!(queued.is_unstarted() && queued.entered.is_none());
    assert!(worker.anchor.measured(test_model("old").id()).is_some());
    assert!(leaf.anchor.has_data_for_test());
    for chain in [root, worker, leaf] {
        chain
            .frame()
            .unwrap()
            .vm()
            .install_sys_model(Some("old"))
            .unwrap();
    }
    (run, id)
}

fn replace(run: &mut StepRig) -> crate::Result<()> {
    let next = test_model("new");
    let selection = ModelSelection {
        selected_model: Some(next.id().clone()),
        ..ModelSelection::default()
    };
    run.set_models(ModelCatalog::new([next]).unwrap(), selection)
}

fn live_model(chain: &Chain) -> String {
    let vm = chain.frame().unwrap().vm();
    let sys = vm.lua().globals().get::<mlua::Table>("sys").unwrap();
    sys.get("model").unwrap()
}

fn assert_unchanged(scheduler: &Scheduler, before: &[Option<ModelBinding>; 5]) {
    assert_eq!(
        scheduler.models().unwrap().catalog().models(),
        &[test_model("old")]
    );
    assert_eq!(scheduler.inference_refusal, Some(Error::unavailable()));
    let chains = slots(scheduler);
    let [root, _, worker, _, leaf] = chains;
    assert!(worker.anchor.measured(test_model("old").id()).is_some());
    assert!(leaf.anchor.has_data_for_test());
    for (chain, expected) in chains.into_iter().zip(before) {
        let selection = match chain.selection.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => panic!("selection still reserved"),
        };
        assert_eq!(&*selection, expected);
    }
    for chain in [root, worker] {
        assert_eq!(live_model(chain), "old");
    }
}

#[test]
fn a_poisoned_last_live_slot_releases_every_reservation_without_writing() {
    let (mut run, _) = suspended_run();
    let chains = slots(run.scheduler_for_test());
    let before = chains.map(|chain| chain.current_model().unwrap());
    let [_, _, _, _, leaf] = chains;
    leaf.frame().unwrap().vm().poison_live_sys_for_test();
    let error = replace(&mut run).unwrap_err();
    assert_eq!(error.code, ErrorCode::Internal);
    assert!(
        error.message.contains("sys live slot was poisoned"),
        "{error}"
    );
    assert_unchanged(run.scheduler_for_test(), &before);
}

#[test]
fn a_poisoned_queued_selection_rejects_replacement_before_staging() {
    let (mut run, _) = suspended_run();
    let chains = slots(run.scheduler_for_test());
    let before = chains.map(|chain| chain.current_model().unwrap());
    let [_, _, _, queued, _] = chains;
    let selection = Arc::clone(&queued.selection);
    let _ = std::thread::spawn(move || {
        let _guard = selection.lock().unwrap();
        panic!("poison the queued selection");
    })
    .join();
    let error = replace(&mut run).unwrap_err();
    assert_eq!(error.code, ErrorCode::Internal);
    assert!(
        error.message.contains("model selection lock was poisoned"),
        "{error}"
    );
    assert_unchanged(run.scheduler_for_test(), &before);
    let [_, _, _, _, leaf] = slots(run.scheduler_for_test());
    assert_eq!(live_model(leaf), "old");
}

#[test]
fn installation_updates_only_active_slots_and_clears_measured_and_pending_usage() {
    let (mut run, id) = suspended_run();
    replace(&mut run).unwrap();
    let scheduler = run.scheduler_for_test();
    assert_eq!(
        scheduler.models().unwrap().catalog().models(),
        &[test_model("new")]
    );
    assert!(scheduler.inference_refusal.is_none());
    let [root, released, worker, queued, leaf] = slots(scheduler);
    assert!(released.current_model().unwrap().is_none());
    for (chain, limit) in [
        (root, None),
        (worker, Some(512)),
        (queued, None),
        (leaf, Some(512)),
    ] {
        let binding = chain.current_model().unwrap().unwrap();
        assert_eq!(binding.id().name(), "new");
        assert_eq!(
            binding
                .invocation()
                .max_tokens
                .map(std::num::NonZeroU32::get),
            limit
        );
        assert!(!chain.anchor.has_data_for_test());
    }
    run.resume(id, chat_answer(&text("ok")));
    assert_eq!(run.finished().unwrap(), "new:new:new:new");
}
