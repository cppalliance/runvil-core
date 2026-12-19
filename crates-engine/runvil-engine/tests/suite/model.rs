//! Describing models and answering their rounds.

use runvil_engine::ErrorCode;
use runvil_engine::model::{ModelCatalog, ModelId, ThinkingMode};

use super::support::{Reply, Scenario, TestResult, Trace, fail, model, prompt};

fn asking() -> String {
    let lua = "
        store.write('note.md', 'hello')
        return models.infer(store.read('note.md'))
    ";
    prompt("", &[("Greet", lua)])
}

fn run_asking(reply: Reply) -> TestResult<Trace> {
    let scenario = Scenario::replies([reply]).model(model("fast", 32_000, ThinkingMode::Never)?);
    scenario.run(&asking())
}

#[test]
fn a_failed_model_round_fails_the_run_with_the_rounds_code() -> TestResult {
    let fast = model("fast", 32_000, ThinkingMode::Never)?;
    let catalog = ModelCatalog::new([fast])?;
    assert!(
        catalog
            .get(&ModelId::new(ModelId::GATEWAY, "fast")?)
            .is_some()
    );

    let trace = run_asking(fail(ErrorCode::Overloaded))?;
    let error = trace.error()?;
    assert_eq!(
        (error.code, error.located_message()),
        (
            ErrorCode::Overloaded,
            "the model backend is overloaded (at prompt:11)".to_owned()
        )
    );
    Ok(())
}
