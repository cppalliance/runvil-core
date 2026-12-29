//! Standalone callers use the same choices as the prompt examples.

#![cfg(test)]

use runvil_context::InferenceRequest;
use std::num::NonZeroU32;

use runvil_types::{
    Error, InferenceOptions, ModelControls, ModelDescriptor, ModelId, ThinkingEffort,
    ThinkingSupport,
};

fn tokens(n: u32) -> NonZeroU32 {
    NonZeroU32::new(n).expect("positive fixture")
}

fn reviewer(name: &str, window: u32, levels: &[&str]) -> Result<ModelDescriptor, Error> {
    Ok(ModelDescriptor::new(
        ModelId::new("reviews", name)?,
        "Reviewer",
        tokens(window),
        ThinkingSupport::Switchable,
    )
    .with_effort_levels(levels.iter().map(|s| (*s).to_owned()).collect())
    .with_default_effort("medium"))
}

#[test]
fn one_review_uses_the_highest_level_without_changing_the_base() -> Result<(), Error> {
    let model = reviewer("standard", 131_072, &["low", "medium", "high"])?;
    let base = InferenceRequest::prompt(model.id().clone(), "Review this release note.");
    let options = InferenceOptions::default()
        .with_effort(ThinkingEffort::Highest)
        .with_max_tokens(tokens(32_768));
    let review = base.clone().with_options(options).resolve_for(&model)?;
    assert_eq!(
        review.requested_options().effort,
        Some(ThinkingEffort::Highest)
    );
    assert_eq!(review.options().effort, Some(ThinkingEffort::from("high")));
    assert_eq!(base.resolve_for(&model)?.options().effort, None);
    Ok(())
}

#[test]
fn only_an_unavailable_exact_level_triggers_the_chosen_fallback() -> Result<(), Error> {
    let model = reviewer("standard", 65_536, &["low", "medium", "high"])?;
    let base = InferenceOptions::default().with_max_tokens(tokens(4096));
    let review = |level: &str| {
        InferenceRequest::prompt(model.id().clone(), "Check the startup claim.")
            .with_options(base.clone().with_effort(level))
            .resolve_for(&model)
    };
    let selected = match review("xhigh") {
        Err(error) if error.is_unsupported_effort() => review("high")?,
        other => other?,
    };
    assert_eq!(
        selected.options().effort,
        Some(ThinkingEffort::from("high"))
    );
    Ok(())
}

#[test]
fn move_the_same_review_to_a_smaller_deployment() -> Result<(), Error> {
    let large = reviewer("large", 1_000_000, &["medium", "high", "xhigh"])?;
    let local = reviewer("local", 32_768, &["medium", "high"])?;
    let options = InferenceOptions::default()
        .with_effort("highest")
        .with_max_tokens(tokens(4096));
    for (model, expected, input) in [(&large, "xhigh", 995_904), (&local, "high", 28_672)] {
        let review = InferenceRequest::prompt(model.id().clone(), "Review this release note.")
            .with_options(options.clone())
            .resolve_for(model)?;
        assert_eq!(
            review.options().effort,
            Some(ThinkingEffort::from(expected))
        );
        assert_eq!(
            runvil_context::input_limit(model, review.options().max_tokens),
            Some(input)
        );
    }
    Ok(())
}

#[test]
fn a_native_budget_is_separate_from_the_generation_cap() -> Result<(), Error> {
    let model = ModelDescriptor::new(
        ModelId::new("drafts", "fast")?,
        "",
        None,
        ThinkingSupport::Switchable,
    )
    .with_controls(ModelControls {
        budget_range: Some(tokens(1024)..=tokens(8192)),
        budget_below_max_tokens: true,
        ..ModelControls::default()
    });
    let options = InferenceOptions::default()
        .with_thinking_budget(tokens(4096))
        .with_max_tokens(tokens(12_288));
    let draft = InferenceRequest::prompt(model.id().clone(), "Announce the maintenance window.")
        .with_options(options)
        .resolve_for(&model)?;
    assert_eq!(draft.options().thinking_budget, Some(tokens(4096)));
    assert_eq!(draft.options().max_tokens, Some(tokens(12_288)));
    Ok(())
}
